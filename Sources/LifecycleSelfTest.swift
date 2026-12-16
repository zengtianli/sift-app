import AppKit

/// `--lifecycle-self-test [--out <dir>] [--trash-volume <dir>]`: this process is the running app, and the real
/// `sift config …`, `sift update check|install`, `sift hotkey …`, `sift login-item …` and `sift trash` commands are
/// run against it as child processes, the way an agent runs them: the `sift` CLI of this bundle through a symlink
/// named sift, which hands the words to this bundle's app executable or sends them over this app's socket.
///
/// What it is for: a command changes a setting that a running window also holds. The app must follow (the
/// switch, the status line, the imported settings reach the search window, the global shortcut and the index),
/// and nothing the app does may put an older value back. Every verdict on a stored value is read by a fresh
/// process (`sift config status`, `sift status`, `sift config`), never from this app's own memory, and the
/// back-to-back sections run two commands with nothing in between.
///
/// Isolation: it only runs from a throwaway copy of Sift.app with a `test.tianli.sift.` bundle identifier
/// (scripts/accept/lifecycle.sh makes one), so the standard preference domain is a throwaway one. The index is a
/// small fixture in a temporary folder, the shared layer's support and "cloud" folders are temporary, the
/// follow channel is private. Activation policy prohibited: no Dock icon, nothing can be ordered onto the
/// screen. No system-wide key is taken (GlobalHotkey.register) except one obscure combination (⌃⌥⇧⌘F20) held for
/// a moment to see Carbon accept and refuse it; the login item is only noted, never registered with macOS
/// (LoginItem); the only files moved to a Trash are this run's own, on the throwaway volume the wrapper script
/// mounts (their Trash is that volume's, not the owner's). The owner's index, config.json, preferences, iCloud
/// Drive, Trash and running Sift are not opened. Prints one final JSON line and exits 0 (all passed) or 1.
@MainActor
final class LifecycleSelfTest {
    nonisolated(unsafe) private static var base: URL?
    nonisolated(unsafe) private static var outDir: URL?
    nonisolated(unsafe) private static var fixture = ""
    nonisolated(unsafe) private static var trashVolume: URL?
    /// The app under test, unchanged (`--feed-bundle`): its Info.plist still names the HTTPS update feed, which the
    /// wrapper removed from this copy so the update sections read the isolated release record and never the network.
    nonisolated(unsafe) private static var feedBundle: String?
    private static var current: LifecycleSelfTest?
    nonisolated private static let timeoutSeconds = 420.0
    nonisolated private static let progress = NSLock()
    nonisolated(unsafe) private static var step = "start"
    private static let off = "iCloud 配置同步已关闭"
    /// The window renders the shared core's sentence in the UI language; CLI output keeps the original bytes.
    private static var offShown: String { LifecycleText.display(off) }

    private let engine: Engine
    private let search: SearchWindowController
    private let hotkey: GlobalHotkey
    private let configuration: AppConfiguration?
    private let reloads: () -> Int
    private let settings: () -> SettingsWindowController?
    /// Holds the obscure combination while the app is asked to register the same one (Carbon refuses the second).
    private let blocker = GlobalHotkey {}
    private var checks: [(String, Bool)] = []
    private var details: [String: Any] = [:]
    private var commands = 0
    private var link = URL(fileURLWithPath: "/usr/bin/false")
    private var toggle: NSControl?
    private var statusLine: NSTextField?

    // MARK: Before the app starts

    /// Called from main.swift before the app object exists: the fixture, the folders and the environment the
    /// app and every child command will see. Refuses a bundle that is not a throwaway copy.
    nonisolated static func prepareEnvironment(arguments: [String]) {
        guard let identifier = Bundle.main.bundleIdentifier, identifier.hasPrefix(Lifecycle.isolatedBundlePrefix) else {
            emit(["ok": false, "checks": [String: Bool](), "failed": ["throwaway_bundle"],
                  "summary": "生命周期自检只在换了 bundle id 的临时副本里运行（scripts/accept/lifecycle.sh 会做）；当前 \(Bundle.main.bundleIdentifier ?? "无 bundle")"])
            exit(64)
        }
        let files = FileManager.default
        var buffer = [CChar](repeating: 0, count: Int(PATH_MAX))
        // The real path: FSEvents and the engine report /private/var/…, not the /var/… symlink.
        let temporary = realpath(NSTemporaryDirectory(), &buffer) != nil ? String(cString: buffer) : NSTemporaryDirectory()
        let root = URL(fileURLWithPath: temporary, isDirectory: true).appendingPathComponent("sift-lc-\(getpid())", isDirectory: true)
        try? files.removeItem(at: root)
        let tree = root.appendingPathComponent("fixture", isDirectory: true), support = root.appendingPathComponent("support", isDirectory: true)
        for (path, text) in [("docs/README.md", "a"), ("docs/notes.txt", "b"), ("skipme/hidden-target.md", "c"), (".hidden/secret.key", "d")] {
            let url = tree.appendingPathComponent(path)
            try? files.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            files.createFile(atPath: url.path, contents: Data(text.utf8))
        }
        try? files.createDirectory(at: support, withIntermediateDirectories: true)
        let config: [String: Any] = ["root": tree.path, "ignore_paths": [tree.appendingPathComponent(".hidden").path, "/System/Volumes/Data"], "include_paths": [String]()]
        try? JSONSerialization.data(withJSONObject: config, options: [.sortedKeys]).write(to: support.appendingPathComponent("config.json"))
        setenv("SIFT_SUPPORT_DIR", support.path, 1)
        setenv("SIFT_PREFS_DOMAIN", identifier, 1)   // the CLI's read of the window preferences: this throwaway domain
        setenv("APP_LIFECYCLE_SUPPORT_DIR", root.appendingPathComponent("lifecycle", isDirectory: true).path, 1)
        setenv("APP_LIFECYCLE_CLOUD_DIR", root.appendingPathComponent("cloud", isDirectory: true).path, 1)
        setenv("APP_LIFECYCLE_FOLLOW_CHANNEL", "test." + UUID().uuidString.lowercased(), 1)
        unsetenv("SIFT_APP"); unsetenv("SIFT_APP_TIMEOUT"); unsetenv("SIFT_READONLY")
        // The window's own preferences as a fresh Mac has them, written out so the export lists them.
        let defaults = UserDefaults.standard
        defaults.set(true, forKey: "caseInsensitive"); defaults.set(false, forKey: "showFolderScope")
        defaults.set(["kept on this Mac"], forKey: "recentSearches")
        defaults.removeObject(forKey: "hotkey"); defaults.removeObject(forKey: "appLifecycle.configuration.enabled")
        defaults.synchronize()
        base = root; fixture = tree.path
        if let index = arguments.firstIndex(of: "--out"), index + 1 < arguments.count {
            outDir = URL(fileURLWithPath: arguments[index + 1], isDirectory: true)
        } else { outDir = root.appendingPathComponent("out", isDirectory: true) }
        if let outDir { try? files.createDirectory(at: outDir, withIntermediateDirectories: true) }
        if let index = arguments.firstIndex(of: "--trash-volume"), index + 1 < arguments.count {
            trashVolume = URL(fileURLWithPath: arguments[index + 1], isDirectory: true)
        }
        if let index = arguments.firstIndex(of: "--feed-bundle"), index + 1 < arguments.count { feedBundle = arguments[index + 1] }
        // As for the UI self-test: let the fixture's own file events age past the engine's FSEvents start.
        Thread.sleep(forTimeInterval: 1.5)
    }

    static func start(engine: Engine, searchWindow: SearchWindowController, hotkey: GlobalHotkey, configuration: AppConfiguration?,
                      reloads: @escaping () -> Int, settings: @escaping () -> SettingsWindowController?) {
        DispatchQueue.global().asyncAfter(deadline: .now() + timeoutSeconds) {
            progress.lock(); let at = step; progress.unlock()
            emit(["ok": false, "checks": [String: Bool](), "failed": ["timeout"], "summary": "生命周期自检超过 \(Int(timeoutSeconds)) 秒未完成（停在 \(at)）",
                  "preference_domain": Bundle.main.bundleIdentifier ?? ""])
            cleanup()
            exit(1)
        }
        let test = LifecycleSelfTest(engine: engine, search: searchWindow, hotkey: hotkey, configuration: configuration, reloads: reloads, settings: settings)
        current = test
        Task { @MainActor in await test.run() }
    }

    private init(engine: Engine, search: SearchWindowController, hotkey: GlobalHotkey, configuration: AppConfiguration?, reloads: @escaping () -> Int,
                 settings: @escaping () -> SettingsWindowController?) {
        self.engine = engine; self.search = search; self.hotkey = hotkey; self.configuration = configuration; self.reloads = reloads
        self.settings = settings
    }

    // MARK: Helpers

    private func mark(_ name: String) { Self.progress.lock(); Self.step = name; Self.progress.unlock() }

    private func check(_ name: String, _ passed: Bool, _ detail: Any? = nil) {
        checks.append((name, passed))
        if let detail { details[name] = detail }
        if !passed { fputs("lifecycle-self-test FAIL \(name): \(detail.map { "\($0)" } ?? "")\n", stderr) }
    }

    /// Deadlines count time the Mac was awake, so a wait that spans a sleep neither fails nor passes because of it.
    private func awake() -> TimeInterval { ProcessInfo.processInfo.systemUptime }
    private func pause(_ seconds: Double) async { try? await Task.sleep(nanoseconds: UInt64(seconds * 1_000_000_000)) }
    private func wait(_ seconds: Double, until done: () -> Bool) async -> Bool {
        let end = awake() + seconds
        while !done() && awake() < end { await pause(0.02) }
        return done()
    }
    private func eventually(_ seconds: Double, _ done: () async -> Bool) async -> Bool {
        let end = awake() + seconds
        while awake() < end { if await done() { return true }; await pause(0.05) }
        return await done()
    }

    private struct Outcome {
        let code: Int32
        let body: [String: Any]
        let stdout: String
        let stderr: String
        var errorCode: String? { body["code"] as? String }
    }

    /// One command as a child process. The main actor is released while it runs, so this app keeps receiving
    /// the command's notification and its own timers, as a running app does.
    private func launch(_ executable: URL, _ arguments: [String], environment: [String: String]? = nil, directory: URL? = nil) async -> Outcome {
        guard let base = Self.base else { return Outcome(code: -1, body: [:], stdout: "", stderr: "no working folder") }
        commands += 1
        let out = base.appendingPathComponent("out-\(commands).txt"), err = base.appendingPathComponent("err-\(commands).txt")
        FileManager.default.createFile(atPath: out.path, contents: nil); FileManager.default.createFile(atPath: err.path, contents: nil)
        let process = Process()
        process.executableURL = executable; process.arguments = arguments
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle(forWritingAtPath: out.path); process.standardError = FileHandle(forWritingAtPath: err.path)
        if let environment { process.environment = environment }
        if let directory { process.currentDirectoryURL = directory }
        guard (try? process.run()) != nil else { return Outcome(code: -1, body: [:], stdout: "", stderr: "not started") }
        while process.isRunning { await pause(0.005) }
        let stdout = (try? String(contentsOf: out, encoding: .utf8)) ?? "", stderr = (try? String(contentsOf: err, encoding: .utf8)) ?? ""
        try? FileManager.default.removeItem(at: out); try? FileManager.default.removeItem(at: err)
        let body = (try? JSONSerialization.jsonObject(with: Data(stdout.utf8))) as? [String: Any]
        return Outcome(code: process.terminationStatus, body: body ?? [:], stdout: stdout, stderr: stderr)
    }
    /// `sift <words> --json`, as an agent types it.
    private func sift(_ words: String...) async -> Outcome { await launch(link, words + ["--json"]) }
    private func siftText(_ words: String...) async -> Outcome { await launch(link, words) }

    /// Exercise the confirmation, source identity and exclusive destination using only the mounted test volume.
    private func checkPutBack(rows: [[String: String]], file: URL, folder: URL, volume: URL) async {
        let files = FileManager.default
        guard let filePath = rows.first(where: { $0["path"] == file.path })?["trash_path"],
              let folderPath = rows.first(where: { $0["path"] == folder.path })?["trash_path"],
              [filePath, folderPath].allSatisfy({ $0.hasPrefix(volume.path + "/.Trashes/") }) else {
            check("put_back_fixture_is_on_the_private_volume", false)
            return
        }
        let noYes = await sift("trash", "put-back", filePath)
        check("put_back_requires_yes_before_moving", noYes.code == 2 && noYes.errorCode == "confirmation_required"
              && files.fileExists(atPath: filePath) && !files.fileExists(atPath: file.path))
        let untracked = await sift("trash", "put-back", volume.path, "--yes")
        check("put_back_refuses_a_path_sift_never_trashed", untracked.code == 1 && untracked.errorCode == "put_back_failed"
              && files.fileExists(atPath: volume.path))
        let placeholder = Data("new occupant".utf8)
        do {
            let parked = volume.appendingPathComponent("parked-original")
            let trashURL = URL(fileURLWithPath: filePath)
            try files.moveItem(at: trashURL, to: parked)
            try placeholder.write(to: trashURL, options: .withoutOverwriting)
            let changed = await sift("trash", "put-back", filePath, "--yes")
            check("put_back_rejects_reused_trash_path", changed.code == 1 && changed.errorCode == "put_back_failed"
                  && !files.fileExists(atPath: file.path) && (try? Data(contentsOf: trashURL)) == placeholder, changed.stdout)
            try files.moveItem(at: trashURL, to: file) // Occupy the original name; restore the real Trash item for the retry.
            try files.moveItem(at: parked, to: trashURL)
            let mixed = await sift("trash", "put-back", filePath, folderPath, "--yes")
            check("put_back_keeps_occupied_name_and_restores_the_other_folder", mixed.code == 1 && mixed.errorCode == "put_back_failed"
                  && mixed.body["count"] as? Int == 1 && (mixed.body["failed"] as? [[String: String]])?.first?["path"] == file.path
                  && (try? Data(contentsOf: file)) == placeholder && files.fileExists(atPath: filePath)
                  && files.fileExists(atPath: folder.appendingPathComponent("inner.txt").path), mixed.stdout)
            try files.moveItem(at: file, to: parked)
            let retry = await sift("trash", "put-back", filePath, "--yes")
            check("put_back_retries_just_the_remaining_file", retry.code == 0 && retry.body["command"] as? String == "trash put-back"
                  && (retry.body["restored"] as? [[String: String]])?.first?["path"] == file.path
                  && (try? Data(contentsOf: file)) == Data("x".utf8) && !files.fileExists(atPath: filePath), retry.stdout)
        } catch { check("put_back_volume_io", false, error.localizedDescription) }

        // The window's ⌘⌫ (WindowTrash: the shared FileRow.trash, no dialog). The status line says what moved, with the
        // shared UndoNotice's Undo; ⌘Z and that button are one step, putting the batch back once through the same
        // FileActions.putBack (the shared FileRow.putBack) as the command, which can put back what the window moved
        // (the same receipt). This run never ends an event, so each case starts on an emptied undo stack
        // (UndoNotice.clearForSelfTest, as the shared part says): its steps are a group of their own.
        let undoFile = volume.appendingPathComponent("window-undo.txt")
        files.createFile(atPath: undoFile.path, contents: placeholder)
        let undoManager = search.window?.undoManager
        UndoNotice.clearForSelfTest(undoManager)
        let batch = search.moveToTrash(urls: [undoFile])
        let notice = search.refreshStatusForTesting().status
        let buttonShown = search.undoButtonShownForTesting
        let moved = !files.fileExists(atPath: undoFile.path)
            && batch.items.first.map { $0.trashed.path.hasPrefix(volume.path + "/.Trashes/") && files.fileExists(atPath: $0.trashed.path) } == true
        let receipt = batch.items.first.map { (try? FileActions.recorded($0.trashed.path))?.transaction == $0.transaction } == true
        undoManager?.undo()
        check("window_trash_moves_without_a_dialog_and_undo_puts_back", moved && receipt && buttonShown && notice.contains(Format.count(1))
              && notice.contains("⌘Z") && (try? Data(contentsOf: undoFile)) == placeholder && !search.undoButtonShownForTesting,
              ["notice": notice, "button": buttonShown, "receipt": receipt])
        UndoNotice.clearForSelfTest(undoManager)
        let second = search.moveToTrash(urls: [undoFile])
        let pressed = search.pressUndoForTesting()
        // In a real event the group is closed and Undo is ⌘Z itself (undo()); in this never-ending event it takes its
        // step off the stack and runs it (UndoNotice). Either way the batch goes back once and Undo goes away.
        check("window_trash_undo_button_puts_back_once", pressed && second.putBackRuns == 1 && (try? Data(contentsOf: undoFile)) == placeholder
              && !search.undoButtonShownForTesting && search.refreshStatusForTesting().status.contains(Format.count(1)),
              ["pressed": pressed, "runs": second.putBackRuns, "status": search.refreshStatusForTesting().status])
        UndoNotice.clearForSelfTest(undoManager)
        let third = search.moveToTrash(urls: [undoFile])
        if let path = third.items.first?.trashed.path {
            let cli = await sift("trash", "put-back", path, "--yes")
            undoManager?.undo()   // the command already put it back: ⌘Z then restores nothing and moves nothing
            check("command_puts_back_what_the_window_moved", cli.code == 0 && (try? Data(contentsOf: undoFile)) == placeholder
                  && !files.fileExists(atPath: path) && search.refreshStatusForTesting().status.contains(undoFile.path), cli.stdout)
        } else { check("command_puts_back_what_the_window_moved", false, third.summary) }
        try? files.removeItem(at: undoFile)
        await checkSpaceTrash(volume: volume)
    }

    /// Window › Space… ⌘⌫ for real, on this run's volume: moved at once with no dialog, the level's numbers go down at
    /// once, ⌘Z and the Undo button put it back and the numbers return.
    private func checkSpaceTrash(volume: URL) async {
        let files = FileManager.default
        let base = volume.appendingPathComponent("space", isDirectory: true)
        do {
            try files.createDirectory(at: base, withIntermediateDirectories: true)
            try Data(repeating: 0x61, count: 1_100_000).write(to: base.appendingPathComponent("big.bin"))
            try Data(repeating: 0x62, count: 1_100_000).write(to: base.appendingPathComponent("other.bin"))
        } catch { check("space_trash_fixture", false, error.localizedDescription); return }
        defer { try? files.removeItem(at: base) }
        let space = SpaceWindowController()
        space.prepareOffscreen(size: NSSize(width: 900, height: 580))
        defer { space.window?.close() }
        guard await space.measureForTesting(base.path), space.select(nameForTesting: "big.bin"), let big = space.selectedURLForTesting else {
            check("space_trash_measured", false, space.allRowNamesForTesting)
            return
        }
        let before = space.levelAllocatedForTesting, summaryBefore = space.summaryForTesting
        UndoNotice.clearForSelfTest(space.window?.undoManager)
        let batch = space.moveToTrash(urls: [big])
        let after = space.levelAllocatedForTesting
        let gone = !files.fileExists(atPath: big.path)
            && batch.items.first.map { $0.trashed.path.hasPrefix(volume.path + "/.Trashes/") && files.fileExists(atPath: $0.trashed.path) } == true
        check("space_trash_moves_at_once_and_numbers_go_down", gone && before > 0 && after < before && after > 0
              && space.summaryForTesting != summaryBefore && !space.allRowNamesForTesting.contains("big.bin")
              && space.allRowNamesForTesting.contains("other.bin") && space.statusForTesting.contains("⌘Z") && space.undoButtonShownForTesting,
              ["before": before, "after": after, "rows": space.allRowNamesForTesting, "status": space.statusForTesting])
        space.window?.undoManager?.undo()
        check("space_undo_puts_back_and_numbers_return", files.fileExists(atPath: big.path) && space.levelAllocatedForTesting == before
              && space.summaryForTesting == summaryBefore && space.allRowNamesForTesting.contains("big.bin")
              && space.selectedURLForTesting == big && !space.undoButtonShownForTesting,
              ["allocated": space.levelAllocatedForTesting, "rows": space.allRowNamesForTesting, "status": space.statusForTesting])
        guard space.select(nameForTesting: "other.bin"), let other = space.selectedURLForTesting else {
            check("space_undo_button_puts_back", false, space.allRowNamesForTesting)
            return
        }
        UndoNotice.clearForSelfTest(space.window?.undoManager)
        let otherBatch = space.moveToTrash(urls: [other])
        let dropped = space.levelAllocatedForTesting < before
        let pressed = space.pressUndoForTesting()
        check("space_undo_button_puts_back", pressed && dropped && otherBatch.putBackRuns == 1 && files.fileExists(atPath: other.path)
              && space.levelAllocatedForTesting == before && !space.undoButtonShownForTesting,
              ["pressed": pressed, "allocated": space.levelAllocatedForTesting, "status": space.statusForTesting])
    }

    /// A control of the Settings window object by its accessibility identifier, on whichever page it sits.
    private func control(_ identifier: String, in panel: SettingsWindowController?) -> NSControl? {
        guard let panel, let tabs = Mirror(reflecting: panel).descendant("tabs") as? NSTabView else { return nil }
        func find(_ view: NSView) -> NSControl? {
            if let control = view as? NSControl, control.accessibilityIdentifier() == identifier { return control }
            for child in view.subviews { if let found = find(child) { return found } }
            return nil
        }
        for item in tabs.tabViewItems { if let found = item.view.flatMap(find) { return found } }
        return nil
    }

    private var shown: Bool? {
        if let button = toggle as? NSButton { return button.state == .on }
        if let control = toggle as? NSSwitch { return control.state == .on }
        return nil
    }
    /// The stored switch as a fresh process reads it; nil when the read itself failed.
    private func stored() async -> Bool? {
        let status = await sift("config", "status")
        return status.code == 0 ? status.body["sync_enabled"] as? Bool : nil
    }
    /// For `seconds`, the app, its window and every fresh read of the stored value all stay at `target`.
    private func holds(_ target: Bool, _ seconds: Double) async -> Bool {
        let end = awake() + seconds
        repeat {
            guard configuration?.enabled == target, shown == target, await stored() == target else { return false }
            await pause(0.03)
        } while awake() < end
        return true
    }
    private func sync(_ target: Bool) async -> Outcome { await sift("config", "sync", target ? "on" : "off", "--yes") }
    private var unfollowed: [[String: Any]] = []
    private func follows(_ target: Bool) async -> Bool {
        let began = awake(), clock = Date()
        let followed = await wait(6) { configuration?.enabled == target && shown == target && (statusLine?.stringValue == Self.offShown) == !target }
        if !followed {
            unfollowed.append(["target": target, "enabled": configuration?.enabled ?? false, "shown": shown ?? false,
                               "status": statusLine?.stringValue ?? "", "awake_s": awake() - began, "wall_s": Date().timeIntervalSince(clock)])
        }
        return followed
    }
    private func envelope(_ values: [String: Any], product: String = Lifecycle.productID, version: Int = 1) -> Data {
        (try? JSONSerialization.data(withJSONObject: ["version": version, "product": product, "values": values], options: [.sortedKeys])) ?? Data()
    }
    private func object(_ url: URL) -> [String: Any]? { (try? JSONSerialization.jsonObject(with: Data(contentsOf: url))) as? [String: Any] }
    private func stamp(_ url: URL) -> String {
        guard let attributes = try? FileManager.default.attributesOfItem(atPath: url.path) else { return "absent" }
        return "\((attributes[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0)/\(attributes[.size] ?? 0)"
    }
    /// What a fresh process reads of the portable settings: the window preferences and the index settings on disk.
    private func read() async -> (caseInsensitive: Bool?, folder: Bool?, hotkey: String?, ignore: [String], live: [String], state: String, walks: Int) {
        let status = await sift("status"), config = await sift("config")
        let gui = status.body["gui"] as? [String: Any]
        return (gui?["case_insensitive"] as? Bool, gui?["show_folder_scope"] as? Bool, (gui?["hotkey"] as? [String: Any])?["stored"] as? String,
                config.body["ignore_paths"] as? [String] ?? [], status.body["ignore_paths"] as? [String] ?? [],
                status.body["state"] as? String ?? "", status.body["walks"] as? Int ?? -1)
    }

    // MARK: Run

    private func run() async {
        let files = FileManager.default
        guard let base = Self.base, let outDir = Self.outDir, let identifier = Bundle.main.bundleIdentifier else { return finish() }
        let support = base.appendingPathComponent("support"), lifecycle = base.appendingPathComponent("lifecycle"), cloud = base.appendingPathComponent("cloud")
        let configFile = support.appendingPathComponent("config.json"), cloudFile = cloud.appendingPathComponent(Lifecycle.productID + ".json")
        let hidden = Self.fixture + "/.hidden", skipme = Self.fixture + "/skipme", system = "/System/Volumes/Data"

        mark("isolation")
        let environment = ProcessInfo.processInfo.environment
        check("isolation_in_force", Lifecycle.isolated && Lifecycle.store()?.supportDirectory.path == support.path
              && AppDelegate.supportDirectory.path == support.path && environment["SIFT_PREFS_DOMAIN"] == identifier
              && environment["APP_LIFECYCLE_SUPPORT_DIR"] == lifecycle.path && environment["APP_LIFECYCLE_CLOUD_DIR"] == cloud.path
              && environment["APP_LIFECYCLE_FOLLOW_CHANNEL"]?.hasPrefix("test.") == true,
              ["bundle": identifier, "support": AppDelegate.supportDirectory.path])
        // The same rule decides for the app and for the command; an isolated run on the owner's bundle or folder is refused.
        check("isolated_run_needs_a_throwaway_bundle_and_folder",
              Lifecycle.store(bundleID: Lifecycle.productID, environment: environment) == nil
              && Lifecycle.store(bundleID: identifier, environment: environment.filter { $0.key != "SIFT_SUPPORT_DIR" }) == nil
              && Lifecycle.store(bundleID: nil, environment: environment) == nil
              && Lifecycle.store(bundleID: identifier, environment: environment)?.supportDirectory.path == support.path)
        guard checks.allSatisfy(\.1), configuration != nil else {
            check("lifecycle_installed", configuration != nil)
            return finish()
        }

        // The HTTPS update feed (shared AppUpdateFeed): the app under test registers latest.json on the public GitHub
        // Releases, the source resolves to it, its parser takes a release and refuses another app's or one without
        // sha256, and a first launch defaults to a daily check (in this run's isolated update preferences). Offline:
        // nothing is fetched. Run first, before any section touches the isolated update options.
        mark("update_feed")
        let original = Self.feedBundle.flatMap { Bundle(path: $0) }
        let updateDefaults = AppUpdatePreferences.defaults(identifier), seededBefore = updateDefaults.object(forKey: "appUpdateOptions")
        let feedChecks = original.map { AppUpdateFeed.selfTest(bundleID: identifier, bundle: $0) } ?? ["update.feed_registered": false]
        // The daily-check default it just wrote is put back as it was: the sections below (config status, export, the
        // update options) start from the isolated update preferences of a fresh Mac, and the window re-reads them.
        if let seededBefore { updateDefaults.set(seededBefore, forKey: "appUpdateOptions") } else { updateDefaults.removeObject(forKey: "appUpdateOptions") }
        updateDefaults.synchronize()
        DistributedNotificationCenter.default().postNotificationName(Notification.Name("cyou.tianli.update-options." + identifier), object: nil,
                                                                      userInfo: nil, deliverImmediately: true)
        for (name, passed) in feedChecks.sorted(by: { $0.key < $1.key }) { check(name, passed) }
        check("update.feed_is_the_public_release", original.flatMap { AppUpdateFeed.registeredURL(bundle: $0) }?.absoluteString
              == "https://github.com/zengtianli/sift-app/releases/latest/download/latest.json"
              && AppUpdateFeed.registeredURL(bundle: .main) == nil,
              ["feed_bundle": Self.feedBundle ?? "", "feed": original.flatMap { AppUpdateFeed.registeredURL(bundle: $0) }?.absoluteString ?? ""])

        mark("index")
        let ready = await wait(60) { engine.status().state == .ready }
        check("index_ready", ready && engine.status().files > 0, ["state": engine.status().state.label, "files": engine.status().files] as [String: Any])

        mark("window")
        search.prepareOffscreen(size: NSSize(width: 1000, height: 600))
        let shot = (try? AppLifecycleUI.shared.offscreenSnapshot(to: outDir.appendingPathComponent("lifecycle-window.png"))) ?? [:]
        let window = Mirror(reflecting: AppLifecycleUI.shared)
        toggle = window.descendant("cloudToggle") as? NSControl
        statusLine = window.descendant("syncStatus") as? NSTextField
        check("lifecycle_window_built_offscreen", shot["upgrade_window_offscreen"] == true && shot["upgrade_image_rendered"] == true
              && toggle?.window != nil && toggle?.window?.isVisible == false && statusLine?.window === toggle?.window
              && NSApp.activationPolicy() == .prohibited && NSApp.windows.allSatisfy { !$0.isVisible },
              ["title": toggle?.window?.title ?? "", "shot": shot] as [String: Any])
        check("app_starts_with_sync_off", configuration?.enabled == false && shown == false && statusLine?.stringValue == Self.offShown
              && search.caseInsensitiveForTesting && !search.folderVisibleForTesting && hotkey.combo == nil)

        mark("command")
        let bin = base.appendingPathComponent("bin", isDirectory: true)
        link = bin.appendingPathComponent("sift")
        let cli = Bundle.main.bundleURL.appendingPathComponent("Contents/Resources/bin/sift")
        guard (try? files.createDirectory(at: bin, withIntermediateDirectories: true)) != nil,
              (try? files.createSymbolicLink(at: link, withDestinationURL: cli)) != nil, let executable = Bundle.main.executableURL else {
            check("command_link", false)
            return finish()
        }
        if CommandLine.arguments.contains("--product-basics") {
            await productBasics(base: base, out: outDir, cloud: cloud, cloudFile: cloudFile, configFile: configFile, identifier: identifier)
            return finish()
        }
        // What the lifecycle and cloud folders hold before `config status`: the update-feed section above already wrote and
        // removed its seed there (an empty shared-update.plist since 2026-11-24 put isolated update preferences in this
        // folder). "Status writes nothing" is: nothing added or changed by the status calls, not "the folders do not exist".
        let folderState = { () -> [String: String] in
            var state: [String: String] = [:]
            for dir in [lifecycle, cloud] {
                for name in (files.enumerator(atPath: dir.path)?.allObjects as? [String] ?? []) {
                    let item = dir.appendingPathComponent(name), attributes = try? files.attributesOfItem(atPath: item.path)
                    state[dir.lastPathComponent + "/" + name] = "\((attributes?[.size] as? NSNumber)?.intValue ?? -1)@\((attributes?[.modificationDate] as? Date)?.timeIntervalSince1970 ?? 0)"
                }
            }
            return state
        }
        let beforeStatus = folderState()
        let first = await sift("config", "status")
        let portable = ["defaults.caseInsensitive", "defaults.showFolderScope", "file.0.ignore_paths", "file.0.include_paths", "file.0.root"]
        check("status_reads_the_windows_settings", first.code == 0 && first.body["ok"] as? Bool == true && first.body["command"] as? String == "config status"
              && first.body["has_settings"] as? Bool == true && first.body["sync_enabled"] as? Bool == false
              && first.body["keys"] as? [String] == portable && first.body["problem"] is NSNull && first.body["app_running"] as? Bool == true
              && first.stdout.split(separator: "\n").count == 1, first.stdout)
        // The sentence under the window's switch, read without the window: this app is running and shows 已关闭.
        let firstSentence = first.body["sync_status"] as? [String: Any]
        let asText = await siftText("config", "status")
        check("status_carries_the_windows_sync_sentence", firstSentence?["text"] as? String == Self.off && firstSentence?["live"] as? Bool == true
              && ["app", "derived"].contains(firstSentence?["from"] as? String ?? "") && asText.code == 0 && asText.stdout.contains("同步状态：" + Self.off),
              [first.stdout, asText.stdout])
        let afterStatus = folderState()
        check("status_writes_nothing", afterStatus == beforeStatus,
              afterStatus.filter { beforeStatus[$0.key] != $0.value }.keys.sorted())
        // The CLI adds nothing and drops nothing: the same words to the app executable give the same bytes and exit code.
        var forwarded = true
        for words in [["config", "status", "--json"], ["config", "status"], ["config", "sync", "maybe", "--json"], ["config", "sync", "on", "--json"],
                      ["config", "export", "--json"], ["update", "--json"], ["update", "check", "--json"], ["update", "check"],
                      ["update", "install", "--json"], ["update", "install", "--dry-run", "--json"], ["update", "install", "--no-such", "--json"],
                      ["config", "language", "--json"], ["config", "language"], ["config", "language", "set", "nope", "--json"],
                      ["config", "language", "set", "en", "--dry-run", "--json"]] {
            let ours = await launch(link, words), theirs = await launch(executable, words)
            if ours.code != theirs.code || ours.stdout != theirs.stdout || ours.stderr != theirs.stderr {
                forwarded = false
                details["command_line_forwards_unchanged"] = ["words": words, "cli": [ours.code, ours.stdout, ours.stderr] as [Any], "app": [theirs.code, theirs.stdout, theirs.stderr] as [Any]] as [String: Any]
            }
        }
        check("command_line_forwards_unchanged", forwarded)

        mark("switch")
        for round in 1...3 {
            let on = await sync(true)
            check("round\(round)_command_switches_on", on.code == 0 && on.body["changed"] as? Bool == true && on.body["sync_enabled"] as? Bool == true
                  && on.body["app_running"] as? Bool == true && on.body["check_with"] as? String == "sift config status", on.stdout)
            check("round\(round)_app_follows_on", await follows(true))
            check("round\(round)_on_is_not_written_back", await holds(true, 1.2))
            if round == 1 {
                let uploaded = object(cloudFile)?["values"] as? [String: Any]
                check("sync_on_uploads_through_the_shared_reconcile", uploaded?["file.0.root"] as? String == Self.fixture
                      && uploaded?["defaults.caseInsensitive"] as? Bool == true, uploaded?.keys.sorted() ?? [])
                // With the switch on, a fresh process reads the very sentence this running window shows.
                var read: [String: Any] = [:]
                let sentence = await eventually(6) {
                    read = (await self.sift("config", "status")).body["sync_status"] as? [String: Any] ?? [:]
                    return read["from"] as? String == "app" && read["live"] as? Bool == true && LifecycleText.display(read["text"] as? String ?? "") == self.statusLine?.stringValue
                        && read["text"] as? String != Self.off
                }
                check("sync_status_is_the_running_windows_sentence", sentence, ["read": read, "window": statusLine?.stringValue ?? ""] as [String: Any])
            }
            let turnedOff = await sync(false)
            check("round\(round)_command_switches_off", turnedOff.code == 0 && turnedOff.body["changed"] as? Bool == true && turnedOff.body["sync_enabled"] as? Bool == false, turnedOff.stdout)
            check("round\(round)_app_follows_off", await follows(false))
            check("round\(round)_off_is_not_written_back", await holds(false, 1.2))
        }

        // Back to back: the second command lands while the app is still about to act on the first. From the moment
        // the second command returns, no fresh read may see the first command's value again.
        mark("back_to_back")
        var regressions: [String] = []
        func settled(_ target: Bool, _ label: String) async {
            let end = awake() + 1.5
            while awake() < end {
                if await stored() != target { regressions.append(label); return }
            }
            if !(await follows(target)) { regressions.append(label + ":app") }
        }
        for round in 1...4 {
            _ = await sync(true); _ = await sync(false)
            await settled(false, "on>off#\(round)")
            _ = await sync(true); _ = await follows(true); await pause(0.5)
            _ = await sync(false); _ = await sync(true)
            await settled(true, "off>on#\(round)")
            _ = await sync(false); _ = await follows(false); await pause(0.5)
        }
        check("back_to_back_switches_never_regress", regressions.isEmpty, regressions)

        // The window's own switch and the command are one setting, both ways.
        mark("window_switch")
        if let toggle, let action = toggle.action {
            (toggle as? NSButton)?.state = .on; (toggle as? NSSwitch)?.state = .on
            NSApp.sendAction(action, to: toggle.target, from: toggle)
            let seen = await eventually(6) { await self.stored() == true }
            check("window_switch_is_read_by_the_command", seen && configuration?.enabled == true)
            let back = await sync(false)
            let followed = await follows(false)
            check("command_switch_is_shown_by_the_window", back.code == 0 && followed)
            check("command_switch_stays", await holds(false, 0.6))
        } else { check("window_switch_is_read_by_the_command", false) }

        // A command that only turns the switch brings no settings: the app must not reload for it, also not right
        // after the app stored a preference of its own.
        mark("no_reload")
        let reloadsBefore = reloads()
        search.toggleCase(nil); search.toggleCase(nil)   // the window's own Match Case, there and back (stored each time)
        _ = await sync(true); _ = await follows(true); _ = await sync(false); _ = await follows(false)
        await pause(0.6)
        check("switch_only_commands_do_not_reload_settings", reloads() == reloadsBefore && search.caseInsensitiveForTesting, ["reloads": reloads() - reloadsBefore])

        // Export, then import: the window preferences, the global shortcut and the index settings reach the running app.
        mark("export")
        let exported = base.appendingPathComponent("export.json")
        let export = await sift("config", "export", "-o", exported.path)
        let written = object(exported), exportedValues = written?["values"] as? [String: Any] ?? [:]
        check("export_writes_the_portable_settings_only", export.code == 0 && export.body["path"] as? String == exported.path
              && written?["product"] as? String == Lifecycle.productID && exportedValues.keys.sorted() == portable
              && exportedValues["file.0.ignore_paths"] as? [String] == [hidden, system] && !String(decoding: (try? Data(contentsOf: exported)) ?? Data(), as: UTF8.self).contains("kept on this Mac"),
              exportedValues.keys.sorted())
        let again = await sift("config", "export", "-o", exported.path), forced = await sift("config", "export", "-o", exported.path, "--force")
        check("export_does_not_overwrite_without_force", again.code == 2 && again.errorCode == "file_exists" && forced.code == 0)
        // A relative path is resolved where the command was typed, not where the app executable lives.
        let relative = await launch(link, ["config", "export", "-o", "here.json", "--json"], directory: base)
        check("relative_paths_resolve_where_the_command_was_typed", relative.code == 0 && relative.body["path"] as? String == base.appendingPathComponent("here.json").path
              && files.fileExists(atPath: base.appendingPathComponent("here.json").path), relative.stdout)

        mark("import")
        let found = await siftText("search", "hidden-target")
        let before = await read(), reloadsAtImport = reloads()
        var values = exportedValues
        values["defaults.caseInsensitive"] = false; values["defaults.showFolderScope"] = true; values["defaults.hotkey"] = "49:1179648"
        values["file.0.ignore_paths"] = [hidden, system, skipme]
        let incoming = base.appendingPathComponent("in.json")
        try? envelope(values).write(to: incoming)
        let configBytes = try? Data(contentsOf: configFile)
        let unconfirmed = await sift("config", "import", incoming.path)
        check("import_needs_yes", unconfirmed.code == 2 && unconfirmed.errorCode == "confirmation_required" && (try? Data(contentsOf: configFile)) == configBytes
              && search.caseInsensitiveForTesting && found.code == 0 && before.caseInsensitive == true && before.walks >= 1, [unconfirmed.stdout, found.code, before.walks] as [Any])
        let imported = await sift("config", "import", incoming.path, "--yes")
        check("import_command", imported.code == 0 && imported.body["imported"] as? Bool == true && imported.body["sync"] == nil
              && imported.body["sync_enabled"] as? Bool == false, imported.stdout)
        let reread = await wait(8) { self.reloads() > reloadsAtImport && !self.search.caseInsensitiveForTesting && !self.search.folderVisibleForTesting
            && self.hotkey.combo?.stored == "49:1179648" && AppSettings.hotkey?.stored == "49:1179648" }
        check("app_rereads_imported_preferences_and_shortcut", reread, ["reloads": reloads() - reloadsAtImport, "case_insensitive": search.caseInsensitiveForTesting,
                                                                        "folder_field": search.folderVisibleForTesting, "shortcut": hotkey.combo?.stored ?? ""] as [String: Any])
        // The index follows: the running engine re-indexes with the imported skip list, as a fresh process sees it.
        let reindexed = await eventually(45) { let now = await self.read(); return now.live == [hidden, system, skipme] && now.state == "ready" && now.walks > before.walks }
        let gone = await siftText("search", "hidden-target")
        check("running_index_follows_the_imported_settings", reindexed && gone.code == 1, ["search_exit": gone.code])
        check("import_leaves_the_switch_alone", await holds(false, 0.8))
        // Nothing the app did after the import put an older value back: every fresh read stays at the imported values.
        var kept = true
        let end = awake() + 1.5
        while awake() < end {
            let now = await read()
            if now.caseInsensitive != false || now.folder != true || now.hotkey != "49:1179648" || now.ignore != [hidden, system, skipme] { kept = false; break }
        }
        check("import_is_not_written_back", kept)
        let history = await sift("history")
        let backups = (try? files.contentsOfDirectory(atPath: lifecycle.appendingPathComponent(Lifecycle.productID + "/Backups").path)) ?? []
        check("import_backs_up_and_keeps_what_is_not_portable", backups.count == 1 && history.body["items"] as? [String] == ["kept on this Mac"], [backups.count, history.stdout] as [Any])

        // Clear Recent Searches as a command: the saved list goes, the running window drops its copy, and the next
        // search the window records does not bring the old entries back.
        mark("history")
        let keptWithoutYes = await sift("history", "clear"), stillThere = await sift("history")
        check("history_clear_needs_yes", keptWithoutYes.code == 2 && keptWithoutYes.errorCode == "confirmation_required"
              && stillThere.body["total"] as? Int == 1 && search.historyForTesting == ["kept on this Mac"], keptWithoutYes.stdout)
        let cleared = await sift("history", "clear", "--yes")
        let dropped = await wait(6) { self.search.historyForTesting.isEmpty }
        let afterClear = await sift("history")
        check("history_clear_reaches_the_store_and_the_running_window", cleared.code == 0 && cleared.body["cleared"] as? Int == 1 && dropped
              && afterClear.body["total"] as? Int == 0, [cleared.stdout, afterClear.stdout])
        search.setQuery("fresh query")
        search.focusSearch(nil)
        if let editor = search.window?.fieldEditor(true, for: search.searchFieldForTesting) as? NSTextView {
            _ = search.control(search.searchFieldForTesting, textView: editor, doCommandBy: #selector(NSResponder.insertNewline(_:)))   // ↩ records it
        }
        let recorded = await eventually(6) { (await self.sift("history")).body["items"] as? [String] == ["fresh query"] }
        check("cleared_history_is_not_written_back", recorded && search.historyForTesting == ["fresh query"], search.historyForTesting)
        _ = await sift("history", "clear", "--yes"); let twice = await sift("history", "clear", "--yes")
        let emptied = await wait(6) { self.search.historyForTesting.isEmpty }
        check("history_clear_twice_is_fine", twice.code == 0 && twice.body["cleared"] as? Int == 0 && emptied)
        search.setQuery("")

        // Refused imports change nothing.
        mark("bad_imports")
        let foreign = base.appendingPathComponent("foreign.json"), notAllowed = base.appendingPathComponent("not-allowed.json"), wrongVersion = base.appendingPathComponent("version.json")
        try? envelope(values, product: "someone.else").write(to: foreign)
        try? envelope(["defaults.recentSearches": ["x"]]).write(to: notAllowed)
        try? envelope(values, version: 2).write(to: wrongVersion)
        let goodBytes = try? Data(contentsOf: configFile)
        var refused: [Outcome] = []
        for file in [foreign, notAllowed, wrongVersion] { refused.append(await sift("config", "import", file.path, "--yes")) }
        let absent = await sift("config", "import", base.appendingPathComponent("absent.json").path, "--yes")
        let afterRefusals = await read()
        check("bad_imports_are_refused_and_change_nothing", refused.allSatisfy { $0.code == 1 && $0.errorCode == "import_rejected" && $0.body["error"] is String }
              && absent.code == 1 && absent.errorCode == "not_found" && (try? Data(contentsOf: configFile)) == goodBytes && afterRefusals.caseInsensitive == false
              && afterRefusals.ignore == [hidden, system, skipme], refused.map(\.stdout) + [absent.stdout])
        // With sync on, an import reaches the cloud copy and the app; nothing puts the old values back, also not
        // after two imports back to back.
        mark("synced_import")
        _ = await sync(true)
        check("app_follows_on_before_synced_import", await follows(true))
        var earlier = values, later = values
        earlier["defaults.showFolderScope"] = false; earlier["file.0.ignore_paths"] = [hidden, system]
        later["defaults.showFolderScope"] = true; later["defaults.caseInsensitive"] = true; later["file.0.ignore_paths"] = [hidden, system, skipme]
        let firstFile = base.appendingPathComponent("first.json"), secondFile = base.appendingPathComponent("second.json")
        try? envelope(earlier).write(to: firstFile); try? envelope(later).write(to: secondFile)
        let walksBefore = (await read()).walks
        let carried = await sift("config", "import", firstFile.path, "--yes")
        func cloudValues() -> [String: Any] { object(cloudFile)?["values"] as? [String: Any] ?? [:] }
        check("import_while_syncing_reaches_the_cloud_copy", carried.code == 0 && (carried.body["sync"] as? [String: Any])?["completed"] as? Bool == true
              && cloudValues()["defaults.showFolderScope"] as? Bool == false && cloudValues()["file.0.ignore_paths"] as? [String] == [hidden, system], carried.stdout)
        var syncedKept = true
        var until = awake() + 1.5
        while awake() < until {
            let now = await read(), switchOn = await stored()
            if now.folder != false || now.ignore != [hidden, system] || cloudValues()["defaults.showFolderScope"] as? Bool != false || switchOn != true { syncedKept = false; break }
        }
        check("synced_import_is_not_written_back", syncedKept)
        let shownSynced = await wait(8) { !self.search.folderVisibleForTesting }
        let backIndexed = await eventually(45) { let now = await self.read(); return now.live == [hidden, system] && now.state == "ready" && now.walks > walksBefore }
        let foundAgain = await siftText("search", "hidden-target")
        check("app_and_index_show_the_synced_import", shownSynced && backIndexed && foundAgain.code == 0, ["search_exit": foundAgain.code])
        check("sync_stays_on_after_the_import", await follows(true))
        _ = await sift("config", "import", firstFile.path, "--yes"); let last = await sift("config", "import", secondFile.path, "--yes")
        var lastKept = last.code == 0
        until = awake() + 1.5
        while lastKept && awake() < until {
            let now = await read()
            if now.folder != true || now.caseInsensitive != true || now.ignore != [hidden, system, skipme] || cloudValues()["defaults.showFolderScope"] as? Bool != true
                || cloudValues()["defaults.caseInsensitive"] as? Bool != true || cloudValues()["file.0.ignore_paths"] as? [String] != [hidden, system, skipme] { lastKept = false }
        }
        let settledOnLast = await wait(8) { !self.search.folderVisibleForTesting && self.search.caseInsensitiveForTesting }
        let indexOnLast = await eventually(45) { let now = await self.read(); return now.live == [hidden, system, skipme] && now.state == "ready" }
        check("back_to_back_imports_keep_the_last", lastKept && settledOnLast && indexOnLast, ["stored": lastKept, "window": settledOnLast, "index": indexOnLast])
        _ = await sync(false)
        let finalOff = await follows(false)
        check("app_follows_final_off", finalOff)
        check("final_off_stays", await holds(false, 0.6))

        // Index settings the engine cannot read (here a number for the root) never reach the index: the running app
        // puts its own settings back, as it does for the window's 导入配置…. Last of the imports, with sync off: the
        // shared layer keeps an import made while sync is off as pending, and it would win at the next sync on.
        mark("unreadable")
        let current = (await read()).ignore
        var broken = later
        broken["file.0.root"] = 5
        let brokenFile = base.appendingPathComponent("broken.json")
        try? envelope(broken).write(to: brokenFile)
        _ = await sift("config", "import", brokenFile.path, "--yes")
        let restored = await eventually(10) { let config = await self.sift("config"); return config.code == 0 && config.body["root"] as? String == Self.fixture
            && config.body["ignore_paths"] as? [String] == current }
        let stillIndexed = await sift("status")
        check("unreadable_index_settings_are_put_back_by_the_running_app", restored && stillIndexed.body["root"] as? String == Self.fixture
              && stillIndexed.body["state"] as? String == "ready", stillIndexed.stdout)

        // Like `config set`: what can rewrite config.json is refused while no Sift answers for that folder.
        mark("not_running")
        let empty = base.appendingPathComponent("no-app", isDirectory: true)
        try? files.createDirectory(at: empty, withIntermediateDirectories: true)
        var elsewhere = ProcessInfo.processInfo.environment
        elsewhere["SIFT_SUPPORT_DIR"] = empty.path
        let stopped = await launch(link, ["config", "import", incoming.path, "--yes", "--json"], environment: elsewhere)
        let stoppedSync = await launch(link, ["config", "sync", "on", "--yes", "--json"], environment: elsewhere)
        check("import_and_sync_on_need_the_running_app", stopped.code == 3 && stopped.errorCode == "not_running" && stoppedSync.code == 3 && stoppedSync.errorCode == "not_running"
              && ((try? files.contentsOfDirectory(atPath: empty.path)) ?? ["?"]).isEmpty, [stopped.stdout, stoppedSync.stdout])

        // Errors keep sift's shape: one JSON object with error as text, exit, plus command and code; the reason on stderr.
        mark("errors")
        let usage = await sift("config", "sync", "maybe"), unknown = await sift("config", "status", "--no-such"), bare = await sift("update")
        check("usage_errors_exit_2_in_sifts_failure_shape", [usage, unknown, bare].allSatisfy { $0.code == 2 && $0.errorCode == "usage" && $0.body["ok"] as? Bool == false
            && $0.body["error"] is String && $0.body["exit"] as? Int == 2 && $0.stderr.hasPrefix("sift: ") && $0.stdout.split(separator: "\n").count == 1 }
              && usage.body["command"] as? String == "config sync", [usage.stdout, unknown.stdout, bare.stdout])

        // The top-level help lists every subcommand in the shared layer's own words.
        mark("help")
        let top = await siftText("--help"), own = await siftText("help", "update"), viaVerb = await siftText("config", "sync", "--help")
        let lines = (AppLifecycleCLI.helpRead(Lifecycle.command) + "\n" + AppLifecycleCLI.helpWrite(Lifecycle.command)).split(separator: "\n").map(String.init)
        let listed = lines.count == 8 && lines.allSatisfy { top.stdout.contains("\n" + $0 + "\n") && own.stdout.contains("\n" + $0 + "\n") } && top.stdout.contains(AppLifecycleCLI.helpOptions)
        // Every item of the window has a command now: nothing is announced as missing any more.
        check("help_lines_are_the_shared_layers_own", top.code == 0 && listed && !top.stdout.contains("暂无命令") && !own.stdout.contains("暂无命令")
              && top.stdout.contains(AppLifecycleCLI.helpWindowOnly(windowEntry: AppLifecycleCLI.updatesWindowEntry)) && viaVerb.stdout == own.stdout && viaVerb.code == 0,
              lines.filter { !top.stdout.contains("\n" + $0 + "\n") })

        // 检查更新: only the isolated release record is read (APP_LIFECYCLE_CLOUD_DIR); nothing is downloaded or installed.
        mark("update")
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0"
        let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "0"
        let missing = await sift("update", "check")
        check("update_check_without_a_release_record", missing.code == 1 && missing.errorCode == "check_incomplete"
              && (missing.body["current"] as? [String: String]) == ["version": version, "build": build]
              && (missing.body["source"] as? [String: String]) == ["kind": "private_cloud", "channel": "default"], missing.stdout)
        let feed = cloud.appendingPathComponent("TianliApps/Updates/\(identifier)/default", isDirectory: true)
        try? files.createDirectory(at: feed, withIntermediateDirectories: true)
        func publish(_ version: String, _ build: String) async -> Outcome {
            let record: [String: Any] = ["version": version, "build": build, "bundle_id": identifier, "channel": "default",
                                         "filename": "Sift-\(version).zip", "sha256": String(repeating: "a", count: 64), "size_bytes": 10]
            try? JSONSerialization.data(withJSONObject: record).write(to: feed.appendingPathComponent("release.json"))
            return await sift("update", "check")
        }
        let newer = await publish("99.0", "1"), same = await publish(version, build), older = await publish("0.0.1", "1")
        let upgrade = newer.body["upgrade"] as? [String: Any]
        let text = await siftText("update", "check")
        check("update_check_reads_the_isolated_release_record", newer.code == 0 && newer.body["state"] as? String == "update_available"
              && newer.body["update_available"] as? Bool == true && (newer.body["latest"] as? [String: Any])?["version"] as? String == "99.0"
              && (upgrade?["how"] as? String)?.contains("「\(AppLifecycleCLI.updatesWindowEntry)」") == true && upgrade?["button"] is String
              && same.body["state"] as? String == "up_to_date" && (same.body["upgrade"] as? [String: Any])?["button"] is NSNull
              && older.body["state"] as? String == "ahead_of_channel" && text.code == 0 && !text.stdout.isEmpty
              && ((try? files.contentsOfDirectory(atPath: feed.path)) ?? []) == ["release.json"], [newer.stdout, same.stdout, older.stdout])

        // 升级到新版 as a command, on the isolated release record. Nothing is ever replaced here: the dry run and the
        // missing --yes stop before the package, and the record's package file does not exist, so --yes fails at
        // verification, before the running app (this process) would be asked to quit.
        mark("update_install")
        func record(_ version: String, _ build: String) {
            let record: [String: Any] = ["version": version, "build": build, "bundle_id": identifier, "channel": "default",
                                         "filename": "Sift-\(version).zip", "sha256": String(repeating: "a", count: 64), "size_bytes": 10]
            try? JSONSerialization.data(withJSONObject: record).write(to: feed.appendingPathComponent("release.json"))
        }
        let executableStamp = stamp(executable)
        record("99.0", "1")
        let offered = await sift("update", "check")
        let plan = await sift("update", "install", "--dry-run"), unconfirmed99 = await sift("update", "install")
        let unverified = await sift("update", "install", "--yes")
        record(version, build)
        let nothingNewer = await sift("update", "install", "--yes"), nothingText = await siftText("update", "install", "--yes")
        record("0.0.1", "1")
        let ahead = await sift("update", "install", "--yes")
        let wrong = await sift("update", "install", "--no-such")
        let target = (plan.body["would_install"] as? [String: Any])?["to"] as? [String: String]
        check("update_install_plans_asks_and_replaces_nothing", (offered.body["upgrade"] as? [String: Any])?["command"] as? String == "sift update install --yes"
              && plan.code == 0 && plan.body["dry_run"] as? Bool == true && plan.body["installed"] as? Bool == false && target == ["version": "99.0", "build": "1"]
              && plan.body["installation"] as? String == "bundle" && plan.body["will_quit_app"] as? Bool == true && plan.body["app_running"] as? Bool == true
              && unconfirmed99.code == 2 && unconfirmed99.errorCode == "confirmation_required"
              && unverified.code == 1 && unverified.errorCode == "upgrade_failed" && unverified.body["error"] is String
              && nothingNewer.code == 0 && nothingNewer.body["installed"] as? Bool == false && nothingNewer.body["state"] as? String == "up_to_date"
              && nothingNewer.body["command"] as? String == "update install" && nothingText.code == 0 && !nothingText.stdout.isEmpty
              && ahead.code == 0 && ahead.body["installed"] as? Bool == false && ahead.body["state"] as? String == "ahead_of_channel"
              && wrong.code == 2 && wrong.errorCode == "usage"
              && stamp(executable) == executableStamp && ((try? files.contentsOfDirectory(atPath: feed.path)) ?? []) == ["release.json"],
              [offered.stdout, plan.stdout, unconfirmed99.stdout, unverified.stdout, nothingNewer.stdout, ahead.stdout, wrong.stdout])

        // The global shortcut as commands: the functions the Settings buttons call (HotkeySetting.apply), in this app.
        // Read back by a fresh process each time; the Settings window object the menu would present follows unasked.
        mark("hotkey")
        let panel = settings()
        _ = await sift("hotkey", "set", "cardinal")
        let preset = await sift("hotkey", "set", "cardinal"), shownPreset = await sift("hotkey"), statusPreset = await sift("status")
        let presetKey = shownPreset.body["hotkey"] as? [String: Any]
        check("hotkey_preset_is_the_settings_button", preset.code == 0 && preset.body["changed"] as? Bool == false && preset.body["command"] as? String == "hotkey set"
              && shownPreset.code == 0 && presetKey?["stored"] as? String == HotkeySetting.cardinal.stored && presetKey?["combo"] as? String == "cmd+shift+space"
              && presetKey?["display"] as? String == HotkeySetting.cardinal.display && shownPreset.body["registered"] as? Bool == true
              && shownPreset.body["in_use"] as? Bool == false && shownPreset.body["running"] as? Bool == true
              && ((statusPreset.body["gui"] as? [String: Any])?["hotkey"] as? [String: Any])?["stored"] as? String == HotkeySetting.cardinal.stored
              && hotkey.combo == HotkeySetting.cardinal && AppSettings.hotkey == HotkeySetting.cardinal
              && panel?.systemSettingsForTesting.recorderTitle == HotkeySetting.cardinal.display && panel?.systemSettingsForTesting.note == "",
              [preset.stdout, shownPreset.stdout, panel?.systemSettingsForTesting.recorderTitle ?? "no settings window"])
        let clearedKey = await sift("hotkey", "clear"), shownCleared = await sift("hotkey"), statusCleared = await sift("status")
        let clearedAgain = await sift("hotkey", "clear")
        check("hotkey_clear_is_the_clear_button", clearedKey.code == 0 && clearedKey.body["changed"] as? Bool == true && clearedKey.body["hotkey"] is NSNull
              && clearedKey.body["registered"] as? Bool == false && shownCleared.body["hotkey"] is NSNull && shownCleared.body["in_use"] as? Bool == false
              && (statusCleared.body["gui"] as? [String: Any])?["hotkey"] is NSNull && hotkey.combo == nil && AppSettings.hotkey == nil
              && panel?.systemSettingsForTesting.recorderTitle == String(localized: "Not Set", table: "Settings") && clearedAgain.code == 0 && clearedAgain.body["changed"] as? Bool == false,
              [clearedKey.stdout, shownCleared.stdout, clearedAgain.stdout])
        let controlOptionK = GlobalHotkey.Combo(keyCode: 40, modifiers: [.control, .option])
        let named = await sift("hotkey", "set", "ctrl+option+k"), shownNamed = await sift("hotkey")
        let shiftOnly = await sift("hotkey", "set", "shift+a"), noModifier = await sift("hotkey", "set", "a"), unknownKey = await sift("hotkey", "set", "cmd+nokey")
        let noWord = await sift("hotkey", "set"), afterRefused = await sift("hotkey")
        check("hotkey_set_takes_a_named_combination_and_refuses_what_the_recorder_refuses", named.code == 0 && named.body["changed"] as? Bool == true
              && (shownNamed.body["hotkey"] as? [String: Any])?["combo"] as? String == "option+ctrl+k" && hotkey.combo == controlOptionK
              && AppSettings.hotkey == controlOptionK && panel?.systemSettingsForTesting.recorderTitle == controlOptionK.display
              && shiftOnly.code == 2 && shiftOnly.errorCode == "invalid_shortcut" && noModifier.code == 2 && noModifier.errorCode == "invalid_shortcut"
              && unknownKey.code == 2 && noWord.code == 2 && (afterRefused.body["hotkey"] as? [String: Any])?["combo"] as? String == "option+ctrl+k",
              [named.stdout, shiftOnly.stdout, noModifier.stdout, unknownKey.stdout, noWord.stdout])
        // Carbon itself, with one combination nobody uses (⌃⌥⇧⌘F20): accepted, then refused while this process holds
        // it elsewhere — the command reports the window's orange note — and accepted again once it is free.
        let obscure = GlobalHotkey.Combo(keyCode: 90, modifiers: [.command, .option, .control, .shift]), spelled = "cmd+option+ctrl+shift+keycode90"
        GlobalHotkey.realInIsolatedRun = obscure
        let accepted = await sift("hotkey", "set", spelled)
        _ = await sift("hotkey", "clear")
        let held = blocker.register(obscure)
        let previousKey = await sift("hotkey","set","ctrl+option+k")
        let refusedKey = await sift("hotkey", "set", spelled), shownRefused = await sift("hotkey")
        let noteShown = panel?.systemSettingsForTesting.note
        blocker.unregister()
        let freed = await sift("hotkey", "set", spelled), shownFreed = await sift("hotkey")
        let noteGone = panel?.systemSettingsForTesting.note
        _ = await sift("hotkey", "clear")
        GlobalHotkey.realInIsolatedRun = nil
        check("carbon_accepts_refuses_and_the_command_reports_the_windows_note", accepted.code == 0 && accepted.body["registered"] as? Bool == true && held
              && previousKey.code == 0 && refusedKey.code == 1 && refusedKey.errorCode == "in_use" && refusedKey.body["in_use"] as? Bool == true && refusedKey.body["registered"] as? Bool == true
              && (refusedKey.body["hotkey"] as? [String: Any])?["stored"] as? String == controlOptionK.stored && refusedKey.body["error"] is String
              && shownRefused.code == 0 && shownRefused.body["in_use"] as? Bool == true && noteShown == SiftText.title(HotkeySetting.inUseNote)
              && freed.code == 0 && freed.body["registered"] as? Bool == true && shownFreed.body["in_use"] as? Bool == false && noteGone == ""
              && hotkey.combo == nil && AppSettings.hotkey == nil,
              [accepted.stdout, refusedKey.stdout, shownRefused.stdout, freed.stdout, noteShown ?? "no settings window"])

        // Open Sift at login as a command: the checkbox's function (LoginItem.set). An isolated run only notes the
        // request, so macOS is never asked; what is checked is command → app → the same function → status → window.
        mark("login_item")
        let loginBefore = await sift("login-item"), statusLoginBefore = await sift("status")
        let loginOn = await sift("login-item", "on"), loginShown = await sift("login-item"), statusLoginOn = await sift("status")
        let checkedOn = panel?.systemSettingsForTesting.loginChecked
        let loginOnAgain = await sift("login-item", "on")
        let loginOff = await sift("login-item", "off"), statusLoginOff = await sift("status")
        let checkedOff = panel?.systemSettingsForTesting.loginChecked
        let loginBad = await sift("login-item", "maybe"), loginText = await siftText("login-item")
        check("login_item_is_the_checkbox", loginBefore.code == 0 && loginBefore.body["login_item"] as? String == "not_registered" && loginBefore.body["enabled"] as? Bool == false
              && statusLoginBefore.body["login_item"] as? String == "not_registered"
              && loginOn.code == 0 && loginOn.body["action"] as? String == "on" && loginOn.body["login_item"] as? String == "enabled" && loginOn.body["changed"] as? Bool == true
              && loginShown.body["enabled"] as? Bool == true && statusLoginOn.body["login_item"] as? String == "enabled" && checkedOn == true
              && loginOnAgain.code == 0 && loginOnAgain.body["changed"] as? Bool == false
              && loginOff.code == 0 && loginOff.body["login_item"] as? String == "not_registered" && loginOff.body["changed"] as? Bool == true
              && statusLoginOff.body["login_item"] as? String == "not_registered" && checkedOff == false
              && loginBad.code == 2 && loginText.code == 0 && loginText.stdout == "login item: not_registered\n",
              [loginBefore.stdout, loginOn.stdout, loginOnAgain.stdout, loginOff.stdout, loginBad.stdout, loginText.stdout])

        // Show in Menu Bar as a command: the switch's own function (MenuBarSetting.set). This run never puts an icon up
        // (AppDelegate.updateMenuBar), so icon_shown stays false here; the stored choice, the open Settings window's
        // switch and a fresh `sift status` are what must agree, whichever side changed it.
        mark("menu_bar")
        let menuSwitch = panel.flatMap { Mirror(reflecting: $0).descendant("menuBar") as? NSSwitch }
        panel?.showSystemSettings()
        func storedMenuBar() async -> Bool? { ((await self.sift("status")).body["gui"] as? [String: Any])?["menu_bar"] as? Bool }
        let menuBefore = await sift("menu-bar"), menuStatusBefore = await storedMenuBar(), switchBefore = menuSwitch?.state
        let menuOff = await sift("menu-bar", "off"), menuStatusOff = await storedMenuBar(), switchOff = menuSwitch?.state
        let menuOffAgain = await sift("menu-bar", "off"), menuShown = await sift("menu-bar"), menuText = await siftText("menu-bar")
        let menuBad = await sift("menu-bar", "maybe")
        check("menu_bar_command_is_the_settings_switch", menuBefore.code == 0 && menuBefore.body["menu_bar"] as? Bool == true
              && menuStatusBefore == true && switchBefore == .on
              && menuOff.code == 0 && menuOff.body["menu_bar"] as? Bool == false && menuOff.body["changed"] as? Bool == true && menuOff.body["action"] as? String == "off"
              && menuStatusOff == false && switchOff == .off && UserDefaults.standard.object(forKey: MenuBarSetting.key) as? Bool == false
              && menuOffAgain.code == 0 && menuOffAgain.body["changed"] as? Bool == false && menuShown.body["menu_bar"] as? Bool == false
              && menuShown.body["icon_shown"] as? Bool == false && menuText.code == 0 && menuText.stdout.hasPrefix("show in menu bar: off\n")
              && menuBad.code == 2 && menuBad.errorCode == "usage" && (menuBad.body["error"] as? [String: Any])?["code"] as? String == "usage",
              [menuBefore.stdout, menuOff.stdout, menuOffAgain.stdout, menuShown.stdout, menuBad.stdout])
        // The window's switch turned back on is what the next command reads.
        menuSwitch?.state = .on
        let menuSent = menuSwitch.flatMap { control in control.action.map { NSApp.sendAction($0, to: control.target, from: control) } } ?? false
        let menuFromWindow = await sift("menu-bar"), menuStatusOn = await storedMenuBar(), menuOnAgain = await sift("menu-bar", "on")
        check("menu_bar_switch_is_read_by_the_command", menuSent && menuFromWindow.body["menu_bar"] as? Bool == true && menuStatusOn == true
              && menuOnAgain.code == 0 && menuOnAgain.body["changed"] as? Bool == false && menuSwitch?.state == .on, [menuFromWindow.stdout, menuOnAgain.stdout])

        // Export Diagnostics… and Report an Issue… as commands: the bytes the two save panels write (SiftDiagnostics),
        // without the search scope. Counters that move by themselves are left out of the comparison.
        mark("diagnostics")
        func steady(_ value: Any?) -> NSDictionary? {
            guard var body = value as? [String: Any] else { return nil }
            for key in ["now", "events", "files", "index_revision", "unsaved_changes", "snapshot_writes", "last_snapshot", "pending_event_batches"] { body[key] = nil }
            return body as NSDictionary
        }
        func parsed(_ data: Data?) -> [String: Any]? { data.flatMap { try? JSONSerialization.jsonObject(with: $0) } as? [String: Any] }
        let diagnosticsFile = base.appendingPathComponent("diagnostics.json"), feedbackFile = base.appendingPathComponent("feedback.json")
        let diagnosticsShown = await sift("diagnostics"), diagnosticsText = await siftText("diagnostics")
        let diagnosticsSaved = await sift("diagnostics", "-o", diagnosticsFile.path)
        let diagnosticsBytes = try? Data(contentsOf: diagnosticsFile)
        let windowDocument = parsed(try? SiftDiagnostics.diagnostics(engine))
        check("diagnostics_are_the_windows_export_without_the_search_scope", diagnosticsShown.code == 0 && diagnosticsSaved.code == 0
              && diagnosticsSaved.body["path"] as? String == diagnosticsFile.path && diagnosticsSaved.body["bytes"] as? Int == diagnosticsBytes?.count
              && windowDocument?["diagnostic_scope"] is String && windowDocument?["state"] as? String == "ready"
              && steady(parsed(diagnosticsBytes)) == steady(windowDocument) && steady(diagnosticsShown.body["diagnostics"]) == steady(windowDocument)
              && steady(parsed(Data(diagnosticsText.stdout.utf8))) == steady(windowDocument)
              && ["root", "support_dir", "ignore_paths", "include_paths"].allSatisfy { windowDocument?[$0] == nil }
              && [diagnosticsShown.stdout, diagnosticsText.stdout, String(decoding: diagnosticsBytes ?? Data(), as: UTF8.self)].allSatisfy { !$0.isEmpty && !$0.contains(Self.fixture) && !$0.contains(support.path) },
              [diagnosticsShown.stdout, diagnosticsSaved.stdout])
        let diagnosticsAgain = await sift("diagnostics", "-o", diagnosticsFile.path), diagnosticsForced = await sift("diagnostics", "-o", diagnosticsFile.path, "--force")
        let diagnosticsNowhere = await sift("diagnostics", "-o", base.appendingPathComponent("absent/diagnostics.json").path), diagnosticsWrong = await sift("diagnostics", "extra")
        func objectCode(_ outcome: Outcome) -> String? { (outcome.body["error"] as? [String: Any])?["code"] as? String }
        check("diagnostics_never_replace_a_file_unasked_and_say_why_they_failed", diagnosticsAgain.code == 2 && objectCode(diagnosticsAgain) == "file_exists"
              && diagnosticsForced.code == 0 && diagnosticsNowhere.code == 1 && objectCode(diagnosticsNowhere) == "export_failed"
              && diagnosticsWrong.code == 2 && objectCode(diagnosticsWrong) == "usage", [diagnosticsAgain.stdout, diagnosticsForced.stdout, diagnosticsNowhere.stdout, diagnosticsWrong.stdout])
        let note = "多选后 ⌘⌫ 没有反应\n第二行"
        let feedbackSaved = await sift("feedback", "--description", note, "-o", feedbackFile.path), feedbackShown = await sift("feedback", "--description", note)
        let feedbackBare = await sift("feedback", "-o", feedbackFile.path, "--force")
        let feedbackDocument = object(feedbackFile), windowReport = parsed(try? SiftDiagnostics.report(note, engine))
        check("feedback_is_the_windows_report_file_and_is_not_sent", feedbackSaved.code == 0 && feedbackDocument?["description"] as? String == note
              && feedbackDocument?.keys.sorted() == windowReport?.keys.sorted() && steady(feedbackDocument?["diagnostics"]) == steady(windowReport?["diagnostics"])
              && (feedbackShown.body["feedback"] as? [String: Any])?["description"] as? String == note && feedbackBare.code == 2 && objectCode(feedbackBare) == "usage"
              && object(feedbackFile)?["description"] as? String == note, [feedbackSaved.stdout, feedbackShown.stdout, feedbackBare.stdout])

        // 界面语言 as a command: the row at the top of Settings, saved by the row's own function. An isolated run keeps
        // the choice in its own folder (language.plist), never in a preference domain. Nothing is reopened.
        mark("language")
        // The one language row of the Settings window is the shared window's first group (Sift's page sits below it and
        // has none of its own since 2026-12-01), so the row is read from the shared window object.
        let languagePopup = (Mirror(reflecting: AppLifecycleUI.shared).descendant("language") as? LifecycleLanguageRow)?.popup, languageFile = lifecycle.appendingPathComponent("language.plist")
        func languageShown() -> LifecycleLanguage? { languagePopup.map { LifecycleLanguage.allCases[max(0, $0.indexOfSelectedItem)] } }
        check("settings_window_has_one_language_row", languagePopup != nil && control("appLanguage", in: panel) == nil,
              ["shared_row": languagePopup != nil, "second_row_on_sifts_own_pages": control("appLanguage", in: panel) != nil])
        let languageBefore = await sift("config", "language"), shownBefore = languageShown()
        let shows = LifecycleText.language.rawValue, other: LifecycleLanguage = LifecycleText.language == .chinese ? .english : .chinese
        check("language_read_is_the_settings_row", languageBefore.code == 0 && languageBefore.body["language"] as? String == "system" && shownBefore == .system
              && (languageBefore.body["choices"] as? [[String: Any]])?.compactMap { $0["id"] as? String } == LifecycleLanguage.allCases.map(\.rawValue)
              && languageBefore.body["app_running"] as? Bool == true && languageBefore.body["app_shows"] as? String == shows
              && !files.fileExists(atPath: languageFile.path), languageBefore.stdout)
        let languageUnconfirmed = await sift("config", "language", "set", other.rawValue), languageDry = await sift("config", "language", "set", other.rawValue, "--dry-run")
        let languageWrong = await sift("config", "language", "set", "fr", "--yes"), languageExtra = await sift("config", "language", "nope")
        func reason(_ outcome: Outcome) -> String? { (outcome.body["error"] as? [String: Any])?["code"] as? String }
        check("language_set_needs_yes_and_a_known_language", languageUnconfirmed.code == 2 && reason(languageUnconfirmed) == "confirmation_required"
              && languageUnconfirmed.errorCode == "confirmation_required" && languageUnconfirmed.body["exit"] as? Int == 2
              && languageDry.code == 0 && languageDry.body["would_change"] as? Bool == true && languageDry.body["language"] as? String == "system"
              && languageWrong.code == 2 && reason(languageWrong) == "usage" && languageExtra.code == 2 && reason(languageExtra) == "usage"
              && !files.fileExists(atPath: languageFile.path) && LifecycleLanguage.current == .system,
              [languageUnconfirmed.stdout, languageDry.stdout, languageWrong.stdout, languageExtra.stdout])
        let languageSet = await sift("config", "language", "set", other.rawValue, "--yes")
        let languageFollowed = await wait(6) { languageShown() == other }
        let languageRead = await sift("config", "language")
        check("language_set_is_stored_and_the_open_settings_row_follows", languageSet.code == 0 && languageSet.body["changed"] as? Bool == true
              && languageSet.body["previous"] as? String == "system" && languageSet.body["needs_reopen"] as? Bool == true
              && languageRead.body["language"] as? String == other.rawValue && languageRead.body["opens_in"] as? String == other.rawValue
              && languageRead.body["app_shows"] as? String == shows && languageRead.body["needs_reopen"] as? Bool == true && languageFollowed
              && NSDictionary(contentsOf: languageFile)?[LifecycleLanguage.key] as? [String] == [other.rawValue],
              [languageSet.stdout, languageRead.stdout, languagePopup?.titleOfSelectedItem ?? "no popup"])
        // And the other way: the row's own choice is what the next command reads.
        if let languagePopup, let action = languagePopup.action {
            languagePopup.selectItem(at: LifecycleLanguage.allCases.firstIndex(of: .english) ?? 0)
            NSApp.sendAction(action, to: languagePopup.target, from: languagePopup)
        }
        let languageFromRow = await sift("config", "language")
        let languageBack = await sift("config", "language", "set", "system", "--yes"), languageAgain = await sift("config", "language", "set", "system", "--yes")
        let languageReset = await wait(6) { languageShown() == .system }
        check("language_row_is_read_by_the_command_and_follow_system_clears_it", languageFromRow.body["language"] as? String == "en"
              && languageBack.code == 0 && languageBack.body["previous"] as? String == "en" && languageAgain.code == 0 && languageAgain.body["changed"] as? Bool == false
              && languageReset && LifecycleLanguage.stored == nil, [languageFromRow.stdout, languageBack.stdout, languageAgain.stdout])
        // A file that cannot be written: no success is claimed. Undone before the next section.
        _ = await sift("config", "language", "set", "en", "--yes")
        try? files.setAttributes([.immutable: true], ofItemAtPath: languageFile.path)
        let languageLocked = await sift("config", "language", "set", "zh-Hans", "--yes")
        try? files.setAttributes([.immutable: false], ofItemAtPath: languageFile.path)
        check("language_that_could_not_be_saved_is_reported", languageLocked.code == 1 && reason(languageLocked) == "language_not_saved"
              && languageLocked.errorCode == "language_not_saved" && languageLocked.body["exit"] as? Int == 1 && languageLocked.stderr.hasPrefix("sift: ")
              && NSDictionary(contentsOf: languageFile)?[LifecycleLanguage.key] as? [String] == ["en"], languageLocked.stdout)
        _ = await sift("config", "language", "set", "system", "--yes")

        mark("completeness")
        let shortcuts = await sift("shortcuts","list")
        let bind = await sift("shortcuts","set","export","ctrl+shift+F18","--scope","app")
        let duplicate = await sift("shortcuts","set","info","ctrl+shift+F18","--scope","app")
        let bound = await sift("shortcuts","list")
        let clearBindings = await sift("shortcuts","clear","all")
        let restoredBindings = await sift("shortcuts","clear","defaults")
        let registry = ShortcutCatalog.rows()
        check("effective_catalog_keeps_fixed_navigation_and_special_key_names",registry.contains{$0["key"] == "cmd+l"} && registry.contains{$0["key"] == "cmd+0"} && registry.contains{$0["key"] == "cmd+delete"} && !registry.contains{($0["key"] ?? "").contains("⌫")})
        check("action_shortcuts_roundtrip_special_keys_conflicts_clear_and_defaults",shortcuts.code == 0 && (shortcuts.body["shortcuts"] as? [[String:Any]])?.count == ShortcutAction.all.count && bind.code == 0 && duplicate.code != 0
              && (bound.body["shortcuts"] as? [[String:Any]])?.first(where:{$0["id"] as? String == "export"})?["display"] as? String == "⌃⇧F18"
              && (clearBindings.body["shortcuts"] as? [[String:Any]])?.allSatisfy{$0["stored"] is NSNull} == true && restoredBindings.code == 0,[bind.stdout,duplicate.stdout])
        let saved = await sift("saved","add","夹具搜索","notes","--dir","docs","--case")
        let savedRead = await sift("saved","list")
        let savedExport = await sift("config","export","-o",Self.base!.appendingPathComponent("saved-config.json").path)
        let savedRemove = await sift("saved","remove","夹具搜索")
        check("named_search_preserves_scope_case_and_is_portable",saved.code == 0 && (savedRead.body["searches"] as? [[String:String]])?.first?["folder"] == "docs"
              && (savedRead.body["searches"] as? [[String:String]])?.first?["caseInsensitive"] == "false" && savedExport.code == 0 && (savedRemove.body["searches"] as? [[String:String]])?.isEmpty == true)
        let configBeforeInvalid = try? Data(contentsOf:configFile)
        var invalidImports = true
        for values:[String:Any] in [["file.0.root":"relative"],["file.0.ignore_paths":"/"],["file.1.auto_repair":"yes"],["defaults.shortcuts.v1":["help":["stored":"0:1048576","scope":"app"]]]] {
            let bad = base.appendingPathComponent("invalid-product-config.json")
            try? JSONSerialization.data(withJSONObject:["version":1,"product":Lifecycle.productID,"values":values]).write(to:bad)
            let rejected = await sift("config","import",bad.path,"--yes")
            invalidImports = invalidImports && rejected.code != 0 && (try? Data(contentsOf:configFile)) == configBeforeInvalid
        }
        check("imports_reject_bad_scope_switch_types_and_reserved_shortcuts_before_writing",invalidImports)
        let ownFile = URL(fileURLWithPath:Self.fixture).appendingPathComponent("feature-test.txt")
        try? Data("own fixture".utf8).write(to:ownFile)
        let info = await sift("file","info",ownFile.path)
        let noRename = await sift("file","rename",ownFile.path,"feature-renamed.txt")
        let renamed = await sift("file","rename",ownFile.path,"feature-renamed.txt","--yes")
        check("file_info_and_confirmed_rename_use_own_fixture",info.code == 0 && info.body["size"] as? Int == 11 && noRename.code == 2 && renamed.code == 0 && !files.fileExists(atPath:ownFile.path))
        let exportURL = Self.base!.appendingPathComponent("results.json")
        let resultsExport = await sift("export","notes","-o",exportURL.path)
        let noOverwrite = await sift("export","notes","-o",exportURL.path)
        let csv = await sift("export","notes","-o",Self.base!.appendingPathComponent("results.csv").path,"--format","csv")
        check("result_export_and_overwrite_protection",resultsExport.code == 0 && noOverwrite.code == 2 && csv.code == 0 && files.fileExists(atPath:exportURL.path),[resultsExport.stdout,noOverwrite.stdout,csv.stdout])
        if case .results(let result) = engine.search(query:"notes",folder:nil,caseInsensitive:true) {
            let guiURL = base.appendingPathComponent("gui-results.json")
            let count = try? ResultExporter.write(engine:engine,results:result,to:guiURL,format:0)
            let gui = (try? JSONSerialization.jsonObject(with:Data(contentsOf:guiURL))) as? [String:Any]
            let cli = (try? JSONSerialization.jsonObject(with:Data(contentsOf:exportURL))) as? [String:Any]
            check("gui_and_cli_exports_have_the_same_result_metadata",count == 1 && NSArray(array:gui?["results"] as? [Any] ?? []).isEqual(to:cli?["results"] as? [Any] ?? []))
        } else { check("gui_and_cli_exports_have_the_same_result_metadata",false) }
        search.setQuery("notes")
        _ = await wait(8) { self.search.searchSettledForTesting }
        _ = search.refreshStatusForTesting()
        let stableRows = search.cachedVisibleRowsForTesting
        let stableReloads = search.resultReloadsForTesting
        let stableRefreshes = search.backgroundSearchesForTesting
        let stableSelection = search.selectedRowForTesting
        let stableFrame = search.window!.frame
        var blankDuringEvents = false
        for i in 0..<8 {
            try? Data("unrelated".utf8).write(to:URL(fileURLWithPath:Self.fixture).appendingPathComponent("unrelated-refresh-\(i).dat"))
            await pause(0.35)
            _ = search.refreshStatusForTesting()
            if search.cachedVisibleRowsForTesting != stableRows { blankDuringEvents = true }
        }
        _ = await wait(5) { _ = self.search.refreshStatusForTesting();return self.search.searchSettledForTesting && self.search.backgroundSearchesForTesting > stableRefreshes }
        check("unrelated_live_events_do_not_blank_or_reload_results", !stableRows.isEmpty && !blankDuringEvents
              && search.cachedVisibleRowsForTesting == stableRows && search.resultReloadsForTesting == stableReloads
              && search.selectedRowForTesting == stableSelection && search.window!.frame == stableFrame
              && search.backgroundSearchesForTesting > stableRefreshes,
              ["reloads":search.resultReloadsForTesting-stableReloads,"refreshes":search.backgroundSearchesForTesting-stableRefreshes,"blank":blankDuringEvents])
        let pauseIndex = await sift("index","pause")
        let stoppedRescan = await sift("rescan")
        let pausedPath = URL(fileURLWithPath:Self.fixture).appendingPathComponent("completeness-live.txt")
        search.restoreSavedSearch(["query":"completeness-live","folder":"","caseInsensitive":"true"])
        _ = search.refreshStatusForTesting()
        await pause(0.3);try? Data("paused".utf8).write(to:pausedPath);await pause(2)
        let pausedSearch = await sift("search","completeness-live")
        let resumeIndex = await sift("index","resume")
        let replayed = await eventually(15) { (await self.sift("search","completeness-live")).body["total"] as? Int == 1 }
        let refreshed = await wait(8) { _ = self.search.refreshStatusForTesting();return self.search.rowsForTesting(limit:100).contains{$0.path == pausedPath.path} }
        let policies = await sift("index","set","--auto-repair","off","--auto-save","off")
        let policyStatus = await sift("status")
        _ = await sift("index","set","--auto-repair","on","--auto-save","on")
        check("pause_resume_replays_changes_and_refreshes_open_results",pauseIndex.code == 0 && stoppedRescan.code != 0 && pausedSearch.body["total"] as? Int == 0 && resumeIndex.code == 0 && replayed && refreshed,[pauseIndex.stdout,resumeIndex.stdout])
        check("runtime_controls_match_status",policies.code == 0 && policyStatus.body["auto_repair"] as? Bool == false && policyStatus.body["auto_snapshot"] as? Bool == false)
        let optionsDry = await sift("update","options","--auto-check","on","--interval","6","--dry-run")
        let optionsSet = await sift("update","options","--auto-check","on","--interval","6","--yes")
        let optionsRead = await sift("update","options")
        _ = await sift("update","options","--auto-check","off","--yes")
        check("update_options_cli_roundtrip",optionsDry.code == 0 && optionsDry.body["dry_run"] as? Bool == true && optionsSet.code == 0 && (optionsRead.body["options"] as? [String:Any])?["intervalHours"] as? Int == 6,[optionsSet.stdout,optionsRead.stdout])

        // Move to Trash as a command (FileActions.recycle → NSWorkspace; the windows' ⌘⌫ is WindowTrash), for real, on files
        // this run made on its throwaway volume. Their Trash is that volume's; the owner's Trash is not involved.
        mark("trash")
        if let volume = Self.trashVolume, (try? files.createDirectory(at: volume.appendingPathComponent("folder"), withIntermediateDirectories: true)) != nil {
            let one = volume.appendingPathComponent("one.txt"), two = volume.appendingPathComponent("two.txt"), kept = volume.appendingPathComponent("kept.txt")
            let folder = volume.appendingPathComponent("folder"), link = volume.appendingPathComponent("link"), absent = volume.appendingPathComponent("absent.txt")
            for file in [one, two, kept, folder.appendingPathComponent("inner.txt")] { files.createFile(atPath: file.path, contents: Data("x".utf8)) }
            try? files.createSymbolicLink(at: link, withDestinationURL: kept)
            func there(_ url: URL) -> Bool { (try? files.attributesOfItem(atPath: url.path)) != nil }   // the link itself, not its target
            let asked = await sift("trash", one.path)
            let withAbsent = await sift("trash", absent.path, two.path, "--yes")
            check("trash_needs_yes_and_moves_nothing_when_a_path_is_missing", asked.code == 2 && asked.errorCode == "confirmation_required" && there(one)
                  && withAbsent.code == 1 && withAbsent.errorCode == "not_found" && withAbsent.body["missing"] as? [String] == [absent.path] && there(two),
                  [asked.stdout, withAbsent.stdout])
            let moved = await sift("trash", one.path, folder.path, "--yes")
            let rows = moved.body["trashed"] as? [[String: String]] ?? []
            let inVolumeTrash = rows.count == 2 && rows.allSatisfy { ($0["trash_path"] ?? "").hasPrefix(volume.path + "/.Trashes/") && files.fileExists(atPath: $0["trash_path"] ?? "") }
            check("trash_moves_the_named_files_like_the_menu_item", moved.code == 0 && moved.body["command"] as? String == "trash" && moved.body["count"] as? Int == 2
                  && rows.map { $0["path"] ?? "" } == [one.path, folder.path] && inVolumeTrash && !there(one) && !there(folder) && there(two) && there(kept),
                  [moved.stdout, moved.stderr])
            await checkPutBack(rows: rows, file: one, folder: folder, volume: volume)
            // A relative path is the typed one; a symlink is moved itself and its target stays.
            let relative = await launch(self.link, ["trash", "two.txt", "--yes", "--json"], directory: volume)
            let linkMoved = await sift("trash", link.path, "--yes")
            check("trash_resolves_relative_paths_and_moves_a_link_not_its_target", relative.code == 0
                  && (relative.body["trashed"] as? [[String: String]])?.first?["path"] == two.path && !there(two)
                  && linkMoved.code == 0 && !there(link) && there(kept), [relative.stdout, linkMoved.stdout])
            var noApp = ProcessInfo.processInfo.environment
            noApp["SIFT_SUPPORT_DIR"] = empty.path
            let trashStopped = await launch(self.link, ["trash", kept.path, "--yes", "--json"], environment: noApp)
            let keyStopped = await launch(self.link, ["hotkey", "set", "cardinal", "--json"], environment: noApp)
            let keyShownStopped = await launch(self.link, ["hotkey", "--json"], environment: noApp)
            let loginStopped = await launch(self.link, ["login-item", "on", "--json"], environment: noApp)
            check("trash_hotkey_and_login_item_need_the_running_app", trashStopped.code == 3 && trashStopped.errorCode == "not_running" && there(kept)
                  && keyStopped.code == 3 && keyStopped.errorCode == "not_running" && loginStopped.code == 3 && loginStopped.errorCode == "not_running"
                  && keyShownStopped.code == 3 && keyShownStopped.body["ok"] as? Bool == true && keyShownStopped.body["running"] as? Bool == false
                  && keyShownStopped.body["registered"] is NSNull && hotkey.combo == nil && !LoginItem.enabled,
                  [trashStopped.stdout, keyStopped.stdout, keyShownStopped.stdout, loginStopped.stdout])
        } else {
            check("trash_volume_for_the_run", false, "no --trash-volume (scripts/accept/lifecycle.sh mounts one); the real Move to Trash was not exercised")
        }

        mark("owner")
        check("nothing_on_screen", NSApp.activationPolicy() == .prohibited && NSApp.windows.allSatisfy { !$0.isVisible })
        check("owner_settings_isolated", engine.details()["support_dir"] as? String == support.path
              && Bundle.main.bundleIdentifier?.hasPrefix(Lifecycle.isolatedBundlePrefix) == true
              && Lifecycle.store()?.supportDirectory.path == support.path
              && ProcessInfo.processInfo.environment["SIFT_PREFS_DOMAIN"] == identifier)
        details["back_to_back_regressions"] = regressions
        finish()
    }

    /// Focused Chapter contract, using the actual settings controls, menu target, configuration and updater.
    /// A test cloud folder substitutes only the Apple transport; all product wiring and fresh CLI reads are real.
    private func productBasics(base: URL, out: URL, cloud: URL, cloudFile: URL, configFile: URL, identifier: String) async {
        let files = FileManager.default
        guard let configuration, let panel = settings(), let executable = Bundle.main.executableURL else {
            check("settings.interaction", false, "production settings/configuration unavailable")
            return
        }
        func values(_ file: URL) -> [String: Any] { object(file)?["values"] as? [String: Any] ?? [:] }
        func export(_ name: String) async -> [String: Any] {
            let file = base.appendingPathComponent(name + ".json")
            let outcome = await sift("config", "export", "-o", file.path, "--force")
            details[name] = ["exit": outcome.code, "stdout": outcome.stdout]
            return outcome.code == 0 ? values(file) : [:]
        }
        func reconcile() async -> Error? {
            await withCheckedContinuation { continuation in
                configuration.reconcile { error in continuation.resume(returning: error) }
            }
        }
        mark("basics_settings")
        panel.selectTabForTesting(0)
        let menuToggle = Mirror(reflecting: panel).descendant("menuBar") as? NSSwitch
        menuToggle?.state = .on
        let invoked = menuToggle.flatMap { control in control.action.map { NSApp.sendAction($0, to: control.target, from: control) } } ?? false
        let saved = await export("basics-settings-readback")
        // Menu-bar visibility is deliberately machine-local, so export must not carry it. Read the actual
        // disposable preference domain with an independent CFPreferences client instead of inventing a key.
        let persisted = await launch(URL(fileURLWithPath: "/usr/bin/defaults"), ["read", identifier, "menuBar"])
        check("settings.interaction", invoked && menuToggle?.state == .on && menuToggle?.window?.isVisible == false
              && NSApp.activationPolicy() == .prohibited && UserDefaults.standard.bool(forKey: "menuBar"))
        check("settings.persisted_readback", persisted.code == 0 && persisted.stdout.trimmingCharacters(in: .whitespacesAndNewlines) == "1",
              ["reader": "defaults read <throwaway domain> menuBar", "exit": persisted.code, "stdout": persisted.stdout])
        let originalConfig = try? Data(contentsOf: configFile)
        let bad = base.appendingPathComponent("basics-bad-import.json")
        try? envelope(["file.0.root": "relative"]).write(to: bad)
        let refused = await sift("config", "import", bad.path, "--yes")
        let afterError = await export("basics-settings-after-error")
        check("settings.error_preserves_data", refused.code != 0 && (try? Data(contentsOf: configFile)) == originalConfig
              && NSDictionary(dictionary: saved).isEqual(to: afterError), refused.stdout)
        _ = try? AppLifecycleUI.shared.offscreenSnapshot(to: out.appendingPathComponent("basics-settings.png"))

        mark("basics_shortcuts")
        // ⌘I is Get Info, as in the Finder (owner-standard rule 6, 2026-11-27). Match Case has no default key:
        // it is reached through its Search menu item (and the Aa button), so the action path goes through that item.
        let items = NSApp.mainMenu?.items.flatMap { $0.submenu?.items ?? [] } ?? []
        let caseItem = items.first { $0.action.map(NSStringFromSelector) == "toggleCase:" }
        let infoItem = items.first { $0.action.map(NSStringFromSelector) == "showFileInfo:" }
        let commandI = "34:1048576"
        func shortcut(_ outcome: Outcome, _ id: String) -> [String: Any]? {
            (outcome.body["shortcuts"] as? [[String: Any]])?.first { $0["id"] as? String == id }
        }
        // The menu's items have no fixed target since 2026-11-27 (bae9c9f): they go down the responder chain of the key
        // window. This run has no key window (nothing is on screen), so the item's action is handed to what that chain
        // reaches when the search window is key — its controller (the UI self-test's menu_search_toggleCase checks
        // that resolution on the real menu).
        let caseBefore = search.caseInsensitiveForTesting
        let actionSent = caseItem.flatMap { item in item.action.map { NSApp.sendAction($0, to: item.target ?? search, from: item) } } ?? false
        let caseReadback = await read()
        check("shortcuts.action_path", actionSent && caseItem?.target == nil && caseItem?.keyEquivalent == ""
              && infoItem?.keyEquivalent == "i" && infoItem?.keyEquivalentModifierMask == .command
              && search.caseInsensitiveForTesting != caseBefore && caseReadback.caseInsensitive == !caseBefore,
              ["before": caseBefore, "after": search.caseInsensitiveForTesting, "sent": actionSent,
               "caseKey": caseItem?.keyEquivalent ?? "missing", "infoKey": infoItem?.keyEquivalent ?? "missing"] as [String: Any])
        let cleared = await sift("shortcuts", "clear", "all"), disabled = await sift("shortcuts", "list")
        let disabledMenu = infoItem?.keyEquivalent == ""
        let restored = await sift("shortcuts", "clear", "defaults"), restoredList = await sift("shortcuts", "list")
        check("shortcuts.disable_restore", cleared.code == 0 && shortcut(disabled, "info")?["stored"] is NSNull && disabledMenu
              && restored.code == 0 && shortcut(restoredList, "info")?["stored"] as? String == commandI && infoItem?.keyEquivalent == "i"
              && shortcut(restoredList, "case")?["stored"] is NSNull && caseItem?.keyEquivalent == "",
              [cleared.stdout, disabled.stdout, restoredList.stdout])
        let reserved = await sift("shortcuts", "set", "export", "cmd+a", "--scope", "app")
        let fixed = await sift("shortcuts", "set", "export", "cmd+l", "--scope", "app")
        let bound = await sift("shortcuts", "set", "export", "ctrl+shift+F18", "--scope", "app")
        let duplicate = await sift("shortcuts", "set", "info", "ctrl+shift+F18", "--scope", "app")
        let conflictsRead = await sift("shortcuts", "list")
        // The refused duplicate leaves Get Info on its default ⌘I.
        check("shortcuts.conflict_or_reserved_keys", reserved.code != 0 && fixed.code != 0 && bound.code == 0 && duplicate.code != 0
              && shortcut(conflictsRead, "export")?["display"] as? String == "⌃⇧F18"
              && shortcut(conflictsRead, "info")?["stored"] as? String == commandI,
              [reserved.stdout, fixed.stdout, bound.stdout, duplicate.stdout])
        _ = await sift("shortcuts", "clear", "defaults")

        mark("basics_cloud")
        if let toggle, let action = toggle.action {
            (toggle as? NSButton)?.state = .on; (toggle as? NSSwitch)?.state = .on
            _ = NSApp.sendAction(action, to: toggle.target, from: toggle)
        }
        _ = await follows(true)
        let pushedError = await reconcile()
        let pushed = values(cloudFile)
        var remote = pushed
        remote["defaults.caseInsensitive"] = !search.caseInsensitiveForTesting
        try? envelope(remote).write(to: cloudFile, options: .atomic)
        let pulledError = await reconcile()
        let pulled = await wait(8) { self.search.caseInsensitiveForTesting == remote["defaults.caseInsensitive"] as? Bool }
        let pulledRead = await read()
        check("icloud.push_pull", pushedError == nil && !pushed.isEmpty && pushed["file.0.root"] as? String == Self.fixture
              && pulledError == nil && pulled && pulledRead.caseInsensitive == remote["defaults.caseInsensitive"] as? Bool,
              ["pushedKeys": pushed.keys.sorted(), "pulledCase": pulledRead.caseInsensitive as Any])
        let localBefore = try? Data(contentsOf: configFile)
        let caseAtFallback = search.caseInsensitiveForTesting
        unsetenv("APP_LIFECYCLE_CLOUD_DIR")
        let unavailable = await reconcile()
        let usable = await sift("search", "notes")
        setenv("APP_LIFECYCLE_CLOUD_DIR", cloud.path, 1)
        check("icloud.unavailable_local_fallback", unavailable != nil && configuration.enabled && usable.code == 0
              && usable.body["total"] as? Int == 1 && (try? Data(contentsOf: configFile)) == localBefore
              && search.caseInsensitiveForTesting == caseAtFallback, unavailable?.localizedDescription ?? "missing error")
        let goodCloud = try? Data(contentsOf: cloudFile)
        try? Data("{broken".utf8).write(to: cloudFile, options: .atomic)
        let corrupt = await reconcile()
        let localAfterCorrupt = await read()
        let corruptPreserved = (try? Data(contentsOf: configFile)) == localBefore && localAfterCorrupt.caseInsensitive == caseAtFallback
        if let goodCloud { try? goodCloud.write(to: cloudFile, options: .atomic) }
        let recovered = await reconcile()
        check("icloud.conflict_or_corrupt_recovery", corrupt != nil && corruptPreserved && recovered == nil,
              ["error": corrupt?.localizedDescription ?? "missing error", "recovered": recovered == nil])
        let cloudBeforeDisable = try? Data(contentsOf: cloudFile), localBeforeDisable = try? Data(contentsOf: configFile)
        let off = await sync(false)
        let followedOff = await follows(false)
        await pause(0.3)
        check("icloud.disable_preserves_data", off.code == 0 && followedOff && !configuration.enabled
              && (try? Data(contentsOf: cloudFile)) == cloudBeforeDisable && (try? Data(contentsOf: configFile)) == localBeforeDisable, off.stdout)

        mark("basics_updates")
        let feed = cloud.appendingPathComponent("TianliApps/Updates/\(identifier)/default", isDirectory: true)
        try? files.createDirectory(at: feed, withIntermediateDirectories: true)
        let releaseFile = feed.appendingPathComponent("release.json")
        let release: [String: Any] = ["version": "99.0", "build": "1", "bundle_id": identifier, "channel": "default",
                                     "filename": "Sift-99.0.zip", "sha256": String(repeating: "a", count: 64), "size_bytes": 10]
        let releaseBytes = (try? JSONSerialization.data(withJSONObject: release)) ?? Data()
        try? releaseBytes.write(to: releaseFile)
        let preservedConfig = try? Data(contentsOf: configFile), executableBefore = stamp(executable)
        let historyBefore = (await sift("history")).body["items"] as? [String]
        let available = await sift("update", "check")
        AppLifecycleUI.shared.checkForUpdates(present: false)
        let windowChecked = await wait(8) {
            (Mirror(reflecting: AppLifecycleUI.shared).descendant("status") as? NSTextField)?.stringValue.contains("99.0") == true
        }
        check("updates.check_result", available.code == 0 && available.body["state"] as? String == "update_available"
              && (available.body["latest"] as? [String: Any])?["version"] as? String == "99.0" && windowChecked, available.stdout)
        try? Data("{broken".utf8).write(to: releaseFile)
        let failed = await sift("update", "check")
        try? releaseBytes.write(to: releaseFile)
        let retry = await sift("update", "check")
        check("updates.failure_recovery", failed.code == 1 && failed.body["ok"] as? Bool == false
              && retry.code == 0 && retry.body["state"] as? String == "update_available", [failed.stdout, retry.stdout])
        let options = await sift("update", "options", "--auto-check", "off", "--interval", "6", "--yes")
        let optionsRead = await sift("update", "options")
        let optionsValues = optionsRead.body["options"] as? [String: Any]
        check("updates.options_or_store_entry", options.code == 0 && optionsRead.code == 0 && optionsValues?["intervalHours"] as? Int == 6
              && optionsValues?["automaticCheck"] as? Bool == false, [options.stdout, optionsRead.stdout])
        let plan = await sift("update", "install", "--dry-run"), verificationFailure = await sift("update", "install", "--yes")
        let historyAfter = (await sift("history")).body["items"] as? [String]
        check("updates.data_preservation", plan.code == 0 && plan.body["installed"] as? Bool == false && verificationFailure.code == 1
              && (try? Data(contentsOf: configFile)) == preservedConfig && stamp(executable) == executableBefore && historyAfter == historyBefore
              && files.fileExists(atPath: Self.fixture + "/docs/notes.txt")
              && ((try? files.contentsOfDirectory(atPath: feed.path)) ?? []) == ["release.json"], [plan.stdout, verificationFailure.stdout])
        check("settings.offscreen_isolation", NSApp.activationPolicy() == .prohibited && NSApp.windows.allSatisfy { !$0.isVisible }
              && engine.details()["support_dir"] as? String == base.appendingPathComponent("support").path)
        details["product_basics_scope"] = "Real product and CLI, disposable identity and index; isolated cloud folder tests push/pull/recovery. Apple server cross-device transport and a successful installed-app replacement are not exercised."
    }

    private func finish() {
        mark("done")
        // cfprefsd can finish an earlier owner's write even after Sift exits. Neither process-name probes nor
        // whole-domain timestamps/hashes attribute such a write to this test; validate our private paths instead.
        details["owner_settings_untouched"] = ["checked": false, "reason": "未比较本人数据；其他进程和偏好守护进程的保存不能归因于测试，隔离路径另行核验"]
        let failed = checks.filter { !$0.1 }.map(\.0)
        let ok = !checks.isEmpty && failed.isEmpty
        let summary = ok
            ? "生命周期离屏自检 \(checks.count) 项通过：真实 sift 命令拨开关、导入、导出、检查更新、升级预演、全局快捷键、登录项、移到废纸篓，运行中的 App 跟随，存储值未被写回（共跑命令 \(commands) 条）"
            : "生命周期离屏自检 \(failed.count)/\(checks.count) 项失败：\(failed.joined(separator: ", "))"
        Self.emit(["ok": ok, "checks": Dictionary(checks, uniquingKeysWith: { $0 && $1 }), "failed": failed, "count": checks.count, "summary": summary,
                   "commands_run": commands, "not_followed": unfollowed, "details": details, "screenshots": ["lifecycle-window.png"],
                   "preference_domain": Bundle.main.bundleIdentifier ?? "",
                   "not_covered": ["the owner's real iCloud Drive and preference domain", "fetching the real HTTPS feed on GitHub (its latest.json is only parsed here; this copy reads the isolated record)",
                                   "a physical click on the window's switch", "a window that is actually on screen",
                                   "Carbon registration of an imported global shortcut (an isolated run takes no system-wide key, except ⌃⌥⇧⌘F20 for the hotkey check)",
                                   "a combination another app holds (on this macOS Carbon registers it anyway; the refusal seen here is this process holding it twice)",
                                   "SMAppService: the login item is only noted in an isolated run, macOS is never asked",
                                   "an update install that replaces the app (only the plan, the missing --yes, nothing newer and a package that fails verification)",
                                   "config status while no Sift runs (sync_status from record)",
                                   "the search window's list after sift trash (its files are outside this run's index)",
                                   "owner preference/data hash comparison (not performed; private isolation paths are checked)"]])
        engine.shutdown()   // removes the socket; the index it saves is the fixture's, in the folder removed next
        Self.cleanup()
        exit(ok ? 0 : 1)
    }

    nonisolated private static func cleanup() {
        if let identifier = Bundle.main.bundleIdentifier, identifier.hasPrefix(Lifecycle.isolatedBundlePrefix) {
            UserDefaults.standard.removePersistentDomain(forName: identifier)
            UserDefaults.standard.synchronize()
        }
        if let base { try? FileManager.default.removeItem(at: base) }
    }

    nonisolated private static func emit(_ json: [String: Any]) {
        guard let data = try? JSONSerialization.data(withJSONObject: json, options: [.sortedKeys, .withoutEscapingSlashes]),
              let line = String(data: data, encoding: .utf8) else {
            print(#"{"ok":false,"checks":{},"failed":["encode"],"summary":"JSON encode failed"}"#)
            fflush(stdout)
            return
        }
        print(line)
        fflush(stdout)
    }
}
