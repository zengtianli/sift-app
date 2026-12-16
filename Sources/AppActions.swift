import AppKit
import Carbon.HIToolbox
import CryptoKit
import ServiceManagement

// What the window does to the owner's files and to this Mac's system registrations, each as one function. The menu
// and the Settings buttons call them, and so do the commands `sift trash`, `sift hotkey …`, `sift login-item …` and
// `sift menu-bar …` (AppActions below), so a command and the window cannot drift apart. `sift diagnostics` and
// `sift feedback` get the documents Settings saves (SiftDiagnostics).

enum FileActions {
    struct TrashItem: Codable {
        let transaction: UUID
        let original: URL
        let trashed: URL
        /// Who sat at `trashed` right after the move: the shared `FileRow.Identity` (device, inode, creation time,
        /// type). Put-back checks it there again (`FileRow.putBack`). A receipt written before 2026-11-28 held Sift's
        /// own identity without the type: it reads as nil and is not put back, as FileRow does with any item it did not
        /// identify (none were left on this Mac when it changed).
        let identity: FileRow.Identity?
        var row: [String: String] { ["path": original.path, "trash_path": trashed.path] }
        var moved: FileRow.Moved { FileRow.Moved(original: original, trashed: trashed, identity: identity) }

        init(transaction: UUID, original: URL, trashed: URL, identity: FileRow.Identity?) {
            self.transaction = transaction; self.original = original; self.trashed = trashed; self.identity = identity
        }
        init(from decoder: Decoder) throws {
            let values = try decoder.container(keyedBy: CodingKeys.self)
            transaction = try values.decode(UUID.self, forKey: .transaction)
            original = try values.decode(URL.self, forKey: .original)
            trashed = try values.decode(URL.self, forKey: .trashed)
            identity = (try? values.decodeIfPresent(FileRow.Identity.self, forKey: .identity)) ?? nil
        }
    }

    struct PutBackResult {
        var restored: [TrashItem] = []
        var failed: [(item: TrashItem, reason: String)] = []
    }

    // One private, atomic receipt per returned Trash path. Reading the receipt also works
    // after Sift restarts; an unrelated item subsequently given that name cannot use it.
    private static let receipts = AppDelegate.supportDirectory.appendingPathComponent("trash-receipts", isDirectory: true)
    // Failed writes still support Undo during this session. Accessed on the main thread.
    private static var unsaved: [String: TrashItem] = [:]
    private static func receipt(for path: String) -> URL {
        let digest = SHA256.hash(data: Data(path.utf8)).map { String(format: "%02x", $0) }.joined()
        return receipts.appendingPathComponent(digest)
    }

    static func recorded(_ path: String) throws -> TrashItem {
        if let item = unsaved[path] { return item }
        let data = try Data(contentsOf: receipt(for: path))
        let item = try PropertyListDecoder().decode(TrashItem.self, from: data)
        guard item.trashed.path == path else { throw CocoaError(.fileReadCorruptFile) }
        return item
    }

    /// `sift trash … --yes`: the Finder's own move, so Put Back works.
    /// The completion runs on the main queue with the new locations of what was moved and the error for the rest.
    static func recycle(_ urls: [URL], completion: @escaping ([TrashItem], Error?) -> Void) {
        NSWorkspace.shared.recycle(urls) { moved, workspaceError in
            DispatchQueue.main.async {
                // Identified now, right after the move (FileRow.Moved(original:trashed:)).
                let (items, storageError) = remember(moved.map { FileRow.Moved(original: $0.key, trashed: $0.value) })
                completion(items, workspaceError ?? storageError)
            }
        }
    }

    /// One receipt per item just moved to the Trash (by `recycle` or by a window's ⌘⌫ through the shared FileRow.trash),
    /// so `putBack` — the windows' ⌘Z and Undo, and `sift trash put-back` — can restore it, also after Sift restarts.
    /// A receipt that cannot be written still supports Undo in this session; the first such error is returned.
    static func remember(_ moved: [FileRow.Moved]) -> ([TrashItem], Error?) {
        var error: Error?
        let items = moved.map { TrashItem(transaction: UUID(), original: $0.original, trashed: $0.trashed, identity: $0.identity) }
        for item in items {
            do {
                try FileManager.default.createDirectory(at: receipts, withIntermediateDirectories: true,
                                                       attributes: [.posixPermissions: 0o700])
                try PropertyListEncoder().encode(item).write(to: receipt(for: item.trashed.path), options: .atomic)
                unsaved.removeValue(forKey: item.trashed.path)
            } catch let storageError {
                unsaved[item.trashed.path] = item
                error = error ?? storageError
            }
        }
        return (items, error)
    }

    /// The windows' ⌘Z and Undo, and `sift trash put-back`: the shared `FileRow.putBack` — only the item that was moved
    /// goes back (the same identity in the Trash), never over a name that is taken now — then this move's receipts go.
    static func putBack(_ items: [TrashItem]) -> PutBackResult {
        let shared = FileRow.putBack(items.map(\.moved))
        var restored = shared.restored, failures = shared.failed
        var result = PutBackResult()
        for item in items {
            if let index = restored.firstIndex(of: item.original) {
                restored.remove(at: index)
                result.restored.append(item)
                forget(item)
            } else if let index = failures.firstIndex(where: { $0.url == item.original }) {
                result.failed.append((item, failures.remove(at: index).reason))
            } else {
                result.failed.append((item, FileRowText.gone))
            }
        }
        return result
    }

    /// The receipt of this move only: a later move that landed on the same Trash name keeps its own.
    private static func forget(_ item: TrashItem) {
        let path = item.trashed.path
        if unsaved[path]?.transaction == item.transaction { unsaved.removeValue(forKey: path) }
        if let data = try? Data(contentsOf: receipt(for: path)),
           (try? PropertyListDecoder().decode(TrashItem.self, from: data))?.transaction == item.transaction {
            try? FileManager.default.removeItem(at: receipt(for: path))
        }
    }
}

/// ⌘⌫ in the search window and in Window › Space… (owner-standard rule 6, as the Finder and Clip do): no dialog. The
/// shared FileRow.trash moves the files and words the result; each moved item gets the receipt `sift trash put-back`
/// reads. The window says so on its status line with the shared UndoNotice (`offer`), which registers ⌘Z and shows Undo
/// beside it; either one puts the batch back, once, through `FileActions.putBack` — the shared, identity-checked
/// FileRow.putBack, as the command does. Only the move to the Trash goes through here: it can be undone, so it asks
/// nothing.
final class WindowTrash {
    let items: [FileActions.TrashItem]
    let result: FileRow.TrashResult
    let storageError: Error?
    /// How many times the batch was put back: ⌘Z and Undo are one step (UndoNotice), so at most once.
    private(set) var putBackRuns = 0
    var putBackDone: Bool { putBackRuns > 0 }

    private init(items: [FileActions.TrashItem], result: FileRow.TrashResult, storageError: Error?) {
        self.items = items; self.result = result; self.storageError = storageError
    }

    /// Moves `urls` to the Trash now. ⌘Z is registered by `offer`, not by FileRow.trash (undo: nil), so the two are
    /// never both on the stack.
    static func move(_ urls: [URL]) -> WindowTrash {
        var outcome = FileRow.TrashResult()
        FileRow.trash(urls, undo: nil) { outcome = $0 }
        let (items, error) = FileActions.remember(outcome.moved)
        return WindowTrash(items: items, result: outcome, storageError: error)
    }

    /// What `sift trash` moved (FileActions.recycle, receipts already kept): the search window says so and ⌘Z puts it
    /// back, as after its own ⌘⌫. `error` is what the command could not move or record.
    static func adopt(_ items: [FileActions.TrashItem], error: Error?) -> WindowTrash {
        var result = FileRow.TrashResult()
        result.moved = items.map(\.moved)
        return WindowTrash(items: items, result: result, storageError: error)
    }

    var canPutBack: Bool { !putBackDone && !items.isEmpty }
    var problem: Bool { !result.failed.isEmpty || storageError != nil }

    /// The status line: FileRow's wording (“已移到废纸篓 3 项 · ⌘Z 放回”, and what was not moved and why).
    var summary: String {
        var text = result.summary
        if let storageError { text += (text.isEmpty ? "" : "；") + SiftText.error(storageError).localizedDescription }
        return text
    }

    /// Says `text` (the summary unless given) on the window's status line, registers ⌘Z and shows Undo (the shared
    /// UndoNotice). `then` gets the put-back result, once, after either one. Nothing moved: only said, no Undo.
    @MainActor
    func offer(on notice: UndoNotice, text: String? = nil, lasts: TimeInterval?, then: @escaping (FileActions.PutBackResult) -> Void) {
        let text = text ?? summary
        guard canPutBack else { notice.say(text, problem: problem, lasts: lasts); return }
        notice.offer(text, name: FileRowText.trash, problem: problem, lasts: lasts) { [self] in
            putBackRuns += 1
            then(FileActions.putBack(items))
        }
    }
}

/// Settings › Show/hide Sift from any app.
enum HotkeySetting {
    /// The button Use ⇧⌘Space (as in Cardinal) and `sift hotkey set cardinal`.
    static let cardinal = GlobalHotkey.Combo(keyCode: UInt32(kVK_Space), modifiers: [.command, .shift])
    /// The orange note next to the recorder; `sift hotkey` reports it as in_use.
    static let inUseNote = "新组合已被占用，原快捷键保留"

    struct State {
        let stored: GlobalHotkey.Combo?
        let registered: Bool
        var rejected = false
        /// A combination is stored, but the system did not register it.
        var inUse: Bool { rejected || (stored != nil && !registered) }
    }

    static func state(_ hotkey: GlobalHotkey) -> State {
        State(stored: AppSettings.hotkey, registered: hotkey.combo != nil, rejected: hotkey.rejected)
    }

    /// The recorder, Clear, the preset button, `sift hotkey set` and `sift hotkey clear`: the combination is stored
    /// (nil forgets it), then registered or unregistered. A refused registration leaves it stored, with the note.
    @discardableResult
    static func apply(_ combo: GlobalHotkey.Combo?, to hotkey: GlobalHotkey) -> State {
        if let combo {
            guard hotkey.register(combo) else { return state(hotkey) }
        } else { hotkey.unregister() }
        AppSettings.hotkey = combo
        ShortcutCatalog.write()
        return state(hotkey)
    }
}

/// Settings › Open Sift at login and `sift login-item`: this app as a login item (SMAppService).
enum LoginItem {
    private static let lock = NSLock()
    private static var asked = SMAppService.Status.notRegistered

    /// An isolated run (the lifecycle self-test on its throwaway copy) registers nothing with macOS: it only notes
    /// what was asked for, as GlobalHotkey.register does. `sift status` reads this on its socket thread.
    static var status: SMAppService.Status {
        guard Lifecycle.isolated else { return SMAppService.mainApp.status }
        lock.lock(); defer { lock.unlock() }
        return asked
    }
    static var enabled: Bool { status == .enabled }

    /// The checkbox and `sift login-item on|off`.
    static func set(_ on: Bool) throws {
        if Lifecycle.isolated {
            lock.lock(); asked = on ? .enabled : .notRegistered; lock.unlock()
            return
        }
        if on { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
    }

    /// The names `sift status` gives the same four states (core/src/service.rs).
    static func name(_ status: SMAppService.Status) -> String {
        switch status {
        case .notRegistered: return "not_registered"
        case .enabled: return "enabled"
        case .requiresApproval: return "requires_approval"
        case .notFound: return "not_found"
        @unknown default: return "unknown"
        }
    }
}

/// Settings › Show in Menu Bar and `sift menu-bar`: the stored choice and the icon that follows it. On unless turned
/// off (main.swift registers the default); it stays on this Mac (not in Lifecycle.defaultsKeys).
enum MenuBarSetting {
    static let key = "menuBar"
    /// Puts the icon up or takes it down to match the stored choice, and whether it is up (AppDelegate, which owns it).
    static var apply: () -> Void = {}
    static var iconShown: () -> Bool = { false }

    static var on: Bool { UserDefaults.standard.bool(forKey: key) }

    /// The switch and `sift menu-bar on|off`.
    static func set(_ on: Bool) {
        Prefs.set(on, forKey: key)
        apply()
    }
}

/// The app's side of `sift trash`, `sift hotkey …`, `sift login-item …`, `sift menu-bar …`, `sift diagnostics` and
/// `sift feedback`. The CLI (core/src/bin/sift.rs) sends
/// them over its socket as an `app` request; the core (Service.app_action) calls the handler below on that
/// request's thread. The work is done on the main thread by the functions above, and the windows that show the
/// changed value follow. Replies are one JSON object: ok, and on failure code and error.
enum AppActions {
    private static weak var engine: Engine?
    private static weak var hotkey: GlobalHotkey?
    private static weak var search: SearchWindowController?
    private static var settings: () -> SettingsWindowController? = { nil }

    static func install(engine: Engine, hotkey: GlobalHotkey, search: SearchWindowController,
                        settings: @escaping () -> SettingsWindowController?) {
        self.engine = engine; self.hotkey = hotkey; self.search = search; self.settings = settings
        engine.setActionHandler { request in
            guard let request else { return nil }
            return strdup(AppActions.answer(String(cString: request)))
        }
    }

    private static func answer(_ text: String) -> String {
        guard let request = (try? JSONSerialization.jsonObject(with: Data(text.utf8))) as? [String: Any],
              let action = request["action"] as? String else { return line(failure("usage", "the request names no action")) }
        switch action {
        case "trash": return line(trash(request))
        case "trash_put_back": return line(onMain(seconds: 110) { putBack(request) })
        case "shortcuts", "shortcut_set", "shortcut_clear", "saved", "saved_add", "saved_remove", "file_info", "file_rename":
            return line(onMain(seconds: 20) { features(action, request) })
        case "hotkey", "hotkey_set", "hotkey_clear", "login_item", "login_item_set", "menu_bar", "menu_bar_set":
            return line(onMain(seconds: 20) { system(action, request) })
        case "diagnostics", "feedback": return line(onMain(seconds: 20) { diagnostics(action, request) })
        default: return line(failure("usage", "unknown action \(action)"))
        }
    }

    // MARK: Move to Trash

    private static func features(_ action: String, _ request: [String: Any]) -> [String: Any] {
        guard !Prefs.headless else { return failure("unavailable", "headless 实例不更改窗口设置或本人文件") }
        do {
            switch action {
            case "shortcuts": return ["ok":true,"shortcuts":SiftShortcuts.shared.list()]
            case "shortcut_set":
                guard let id = request["id"] as? String, let stored = request["stored"] as? String,
                      let combo = GlobalHotkey.Combo(stored:stored) else { return failure("usage","需要操作和有效组合键") }
                if let error = SiftShortcuts.shared.set(id, combo:combo, scope:request["scope"] as? String ?? "app") { return failure("invalid_shortcut",error) }
                settings()?.showSystemSettings()
                return ["ok":true,"shortcuts":SiftShortcuts.shared.list()]
            case "shortcut_clear":
                guard let id = request["id"] as? String else { return failure("usage","需要操作 id") }
                if id == "all" { SiftShortcuts.shared.clearAll() }
                else if id == "defaults" { SiftShortcuts.shared.reset() }
                else if let error = SiftShortcuts.shared.set(id, combo:nil, scope:"app") { return failure("usage",error) }
                settings()?.showSystemSettings()
                return ["ok":true,"shortcuts":SiftShortcuts.shared.list()]
            case "saved": return ["ok":true,"searches":SavedSearches.items]
            case "saved_add":
                try SavedSearches.add(name:request["name"] as? String ?? "",query:request["query"] as? String ?? "",folder:request["dir"] as? String ?? "",caseInsensitive:request["case_insensitive"] as? Bool ?? true)
                settings()?.showSystemSettings()
                return ["ok":true,"searches":SavedSearches.items]
            case "saved_remove":
                SavedSearches.remove(request["name"] as? String ?? "")
                settings()?.showSystemSettings()
                return ["ok":true,"searches":SavedSearches.items]
            case "file_info": return try ProductFiles.info(request["path"] as? String ?? "")
            case "file_rename":
                guard request["confirmed"] as? Bool == true else { return failure("confirmation_required","重命名需要 --yes") }
                let path = request["path"] as? String ?? ""
                guard path.hasPrefix("/") else { return failure("usage","请提供绝对路径") }
                let target = try ProductFiles.rename(path,to:request["name"] as? String ?? "")
                search?.resultsMayHaveChanged()
                return ["ok":true,"path":target.path]
            default: return failure("usage","未知操作")
            }
        } catch { return failure("failed",error.localizedDescription) }
    }

    private static func trash(_ request: [String: Any]) -> [String: Any] {
        guard request["confirmed"] as? Bool == true else {
            return failure("confirmation_required", "moving files to the Trash needs the confirmation (sift trash … --yes)")
        }
        guard let paths = request["paths"] as? [String], !paths.isEmpty, paths.allSatisfy({ $0.hasPrefix("/") && $0 != "/" }) else {
            return failure("usage", "trash needs absolute paths")
        }
        var outcome: (moved: [FileActions.TrashItem], error: Error?)?
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.main.async {
            FileActions.recycle(paths.map { URL(fileURLWithPath: $0) }) { moved, error in
                outcome = (moved, error)
                search?.didRecycle(moved, error: error)
                done.signal()
            }
        }
        guard done.wait(timeout: .now() + 110) == .success, let outcome else {
            return failure("timeout", "the move to the Trash did not finish within 110 s; look at the paths before trying again")
        }
        let moved = Dictionary(outcome.moved.map { ($0.original.path, $0.trashed.path) }, uniquingKeysWith: { first, _ in first })
        let trashed = paths.compactMap { path in moved[path].map { ["path": path, "trash_path": $0] } }
        let left = paths.filter { moved[$0] == nil }
        guard !left.isEmpty else {
            var reply: [String: Any] = ["ok": true, "trashed": trashed]
            if let error = outcome.error { reply["warning"] = error.localizedDescription }
            return reply
        }
        // One error comes back for all that stayed; where it names a file, that file gets its own reason.
        let whole = outcome.error?.localizedDescription ?? "the system did not move it"
        let underlying = ((outcome.error as NSError?)?.userInfo["NSUnderlyingErrors"] as? [NSError]) ?? []
        func reason(_ path: String) -> String {
            underlying.first { ($0.userInfo[NSURLErrorKey] as? URL)?.path == path }?.localizedDescription ?? whole
        }
        var reply = failure("trash_failed", "\(left.count) of \(paths.count) could not be moved to the Trash: \(reason(left[0]))")
        reply["trashed"] = trashed
        reply["failed"] = left.map { ["path": $0, "error": reason($0)] }
        return reply
    }

    private static func putBack(_ request: [String: Any]) -> [String: Any] {
        guard request["confirmed"] as? Bool == true else { return failure("confirmation_required", "put-back requires --yes") }
        guard let paths = request["paths"] as? [String], !paths.isEmpty, paths.allSatisfy({ $0.hasPrefix("/") }) else {
            return failure("usage", "put-back needs the trash_path of each item")
        }
        var items: [FileActions.TrashItem] = []
        var failed: [[String: String]] = []
        for path in paths {
            do { items.append(try FileActions.recorded(path)) }
            catch { failed.append(["trash_path": path, "error": "No readable Sift record of the original location"]) }
        }
        let result = FileActions.putBack(items)
        if !result.restored.isEmpty { search?.resultsMayHaveChanged() }
        for (item, reason) in result.failed { failed.append(item.row.merging(["error": reason]) { _, new in new }) }
        var reply: [String: Any] = ["ok": true]
        if let first = failed.first {
            reply = failure("put_back_failed", first["error"] ?? "put-back failed")
            reply["failed"] = failed
        }
        reply["count"] = result.restored.count
        reply["restored"] = result.restored.map(\.row)
        return reply
    }

    // MARK: Diagnostics and the issue report

    /// The bytes the two save panels write, for the command to print or write where the caller said. Read-only here,
    /// so a --headless instance answers too.
    private static func diagnostics(_ action: String, _ request: [String: Any]) -> [String: Any] {
        guard let engine else { return failure("failed", "Sift has no engine yet") }
        do {
            let document: Data
            if action == "feedback" {
                guard let note = request["description"] as? String else { return failure("usage", "feedback needs a description") }
                document = try SiftDiagnostics.report(note, engine)
            } else { document = try SiftDiagnostics.diagnostics(engine) }
            return ["ok": true, "document": String(decoding: document, as: UTF8.self)]
        } catch { return failure("failed", error.localizedDescription) }
    }

    // MARK: Global shortcut, login item and menu bar icon

    private static func system(_ action: String, _ request: [String: Any]) -> [String: Any] {
        // A --headless instance is a verification run: it never takes a system-wide key (the stored combination is
        // the owner's, unregistered here), has no menu bar icon and must not change a login item. Reading the login
        // item and the menu bar choice is harmless.
        if Prefs.headless && action != "login_item" && action != "menu_bar" {
            return failure("unavailable", "this Sift runs --headless (a verification instance): it has no global shortcut or menu bar icon and changes no login item")
        }
        switch action {
        case "login_item": return describe(LoginItem.status)
        case "login_item_set":
            guard let on = request["on"] as? Bool else { return failure("usage", "login_item_set needs on") }
            let before = LoginItem.status
            // Asking for the state it already has registers nothing, as the checkbox cannot be set to what it shows.
            if (before == .enabled) != on {
                do { try LoginItem.set(on) } catch {
                    settings()?.showSystemSettings()
                    return failure("login_item_failed", error.localizedDescription).merging(describe(LoginItem.status)) { mine, _ in mine }
                }
            }
            settings()?.showSystemSettings()
            let now = LoginItem.status
            return describe(now).merging(["changed": now != before]) { $1 }
        case "menu_bar": return describeMenuBar()
        case "menu_bar_set":
            guard let on = request["on"] as? Bool else { return failure("usage", "menu_bar_set needs on") }
            let before = MenuBarSetting.on
            // Asking for the choice it already has stores nothing, as the switch cannot be set to what it shows.
            if before != on { MenuBarSetting.set(on) }
            settings()?.showSystemSettings()
            let now = describeMenuBar()
            guard MenuBarSetting.on == on else {
                return failure("menu_bar_failed", "the choice could not be stored").merging(now) { mine, _ in mine }
            }
            return now.merging(["changed": before != on]) { $1 }
        default: break
        }
        guard let hotkey else { return failure("failed", "Sift has no global shortcut object yet") }
        switch action {
        case "hotkey": return describe(HotkeySetting.state(hotkey))
        case "hotkey_clear": return apply(nil, hotkey)
        default:
            let combo = request["preset"] as? String == "cardinal" ? HotkeySetting.cardinal
                : (request["stored"] as? String).flatMap(GlobalHotkey.Combo.init(stored:))
            guard let combo, combo.isUsable else {
                return failure("invalid_shortcut", "a global shortcut needs a key with cmd, option or ctrl (shift alone is not enough), as the recorder in Settings requires")
            }
            return apply(combo, hotkey)
        }
    }

    private static func apply(_ combo: GlobalHotkey.Combo?, _ hotkey: GlobalHotkey) -> [String: Any] {
        let before = HotkeySetting.state(hotkey)
        let now = HotkeySetting.apply(combo, to: hotkey)
        settings()?.showSystemSettings()
        return describe(now).merging(["changed": before.stored != now.stored || before.registered != now.registered]) { $1 }
    }

    private static func describe(_ state: HotkeySetting.State) -> [String: Any] {
        ["ok": true, "stored": state.stored?.stored ?? NSNull(), "display": state.stored?.display ?? NSNull(),
         "registered": state.registered, "in_use": state.inUse]
    }

    private static func describe(_ status: SMAppService.Status) -> [String: Any] {
        ["ok": true, "login_item": LoginItem.name(status), "enabled": status == .enabled]
    }

    /// `menu_bar` is what the switch shows, `icon_shown` whether this process has the icon up right now.
    private static func describeMenuBar() -> [String: Any] {
        ["ok": true, "menu_bar": MenuBarSetting.on, "icon_shown": MenuBarSetting.iconShown()]
    }

    // MARK: Plumbing

    /// The request's own thread waits here while the main thread does the work.
    private static func onMain(seconds: Double, _ work: @escaping () -> [String: Any]) -> [String: Any] {
        var reply: [String: Any]?
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.main.async { reply = work(); done.signal() }
        guard done.wait(timeout: .now() + seconds) == .success, let reply else {
            return failure("busy", "Sift's main thread did not get to it within \(Int(seconds)) s; read the state before trying again")
        }
        return reply
    }

    private static func failure(_ code: String, _ message: String) -> [String: Any] {
        ["ok": false, "code": code, "error": message]
    }

    private static func line(_ body: [String: Any]) -> String {
        let data = (try? JSONSerialization.data(withJSONObject: body, options: [.sortedKeys, .withoutEscapingSlashes]))
            ?? Data(#"{"ok":false,"code":"failed","error":"the answer could not be written"}"#.utf8)
        return String(decoding: data, as: UTF8.self)
    }
}
