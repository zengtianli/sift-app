// Shared application support.
// 由 vendor-lifecycle.py --files 分发到各产品；不要在产品里改副本）。
//
// ~/Apps/docs/owner-standard.md 第 6 条：行上是一个文件，就照访达来。同一个键、同一个手势做访达里那件事：
//   回车 / 双击 = 打开；空格 = 快速查看（用 QuickPreview.swift，这里只留入口）；⌘C = 拷贝文件（贴进访达、微信、邮件是文件本身）；
//   ⌥⌘C = 拷贝路径；⌘R / “在访达中显示”；⌘⌫ = 移到废纸篓，⌘Z 放回原处；右键是这一行本来就能做的这几样；拖出去给的是原件。
// 产品只说“这一行是哪几个文件”，不各自手写这几样。
//
// 用法：
//   FileRow.open(urls)                         // 回车、双击
//   FileRow.reveal(urls)                       // 在访达中显示
//   FileRow.copy(urls)                         // ⌘C：文件本身 + 路径文字（贴进文本框是路径）
//   FileRow.copyPaths(urls)                    // ⌥⌘C
//   FileRow.trash(urls, undo: window.undoManager) { result in 状态行.stringValue = result.summary; 重新载入 }
//                                              // 移到废纸篓并登记 ⌘Z 放回；放回时再调一次这个回调（result.restored 有值）
//   tableView.menu = FileRow.menu(for: { 选中或右键点的那几行的文件 }, preview: { 开快速查看 }, trash: { urls in … })
//   // SwiftUI：.contextMenu { FileRowMenu(urls: urls, preview: { … }, trash: { … }) }；.onDrag { FileRow.provider(url) }
//   // 产品自己的右键项（排在系统那几项后面，分隔线隔开）：
//   //   FileRow.menu(for: { … }, extra: { urls in [FileRow.Action("recheck", "重新体检") { 重新体检(urls) }, nil, FileRow.Action("copyID", "复制编号") { … }] })
//   //   SwiftUI：FileRowMenu(urls: urls, extra: [FileRow.Action("look", "看文字") { … }])
//   //   子菜单（“放到… ▸”）：FileRow.Action("moveTo", "放到…", submenu: [FileRow.Action("p1", "一号点", on: true) { … }, nil, …])，
//   //   里面照样印键、灰显、打勾；AppKit、SwiftUI、网页桥（files.js 的 submenu）同一份
//   // 这几件事实际怎么办可以换（默认是真的：系统打开、访达里显示、写通用剪贴板）：
//   //   effects: FileRow.Effects(pasteboard: 私有剪贴板, open: { 记下 }, reveal: { 记下 })      // 自检不开别的 App、不开访达、不碰本人的剪贴板
//   //   effects: FileRow.Effects(copy: { urls in 拷产品自己的那份 })                             // “拷贝”、⌘C 换成产品自己的（Initials 拷绑定的文字）
//   //   effects: FileRow.Effects(trashItem: FileRow.folderTrash(目录), putBack: { moved in … })   // 移进哪、怎么放回也能换（自检用一个文件夹当废纸篓）
//   //   actions / menu / handleKey / FileRowMenu / trash 都收 effects，不给就和原来一样。
//   // AppKit 拖出：tableView(_:pasteboardWriterForRow:) 返回 FileRow.dragWriter(url)；
//   //             自己画的视图在 mouseDragged 里 FileRow.beginDrag(urls, from: view, event: event, source: self)
//   // 键盘：在列表的 keyDown 里 if FileRow.handleKey(event, urls: 选中的文件, preview: …, trash: …) { return }
//   //       ⌘R 是产品自己的（刷新）就给 reveal: false：⌘R 交回产品，右键菜单里的“在访达中显示”照旧（同网页桥 files.js 的 reveal: false）
// 废纸篓这一步不替产品决定弹不弹确认框：要确认的产品先自己问，问完再调 trash。
// ⌘Z 放回之前核对废纸篓里那一项还是不是当初移进去的那个（`Identity`：lstat 的设备号 + inode + 创建时间 + 类型），
// 同名的已经换过就不放回、说一句为什么；放回用 RENAME_EXCL，原处有同名的（连坏掉的替身也算）不覆盖。
// 产品 `--self-test` 里并入 `FileRow.selfTest()`（在临时目录里真移、真放回，用一个文件夹当废纸篓，不碰本人的废纸篓、本人的文件、通用剪贴板；
// 产品有自己的隔离目录就 `FileRow.selfTest(in: 那个目录)`）。
import AppKit
import SwiftUI
import UniformTypeIdentifiers

enum FileRowText {
    static func chinese() -> Bool { (Bundle.main.preferredLocalizations.first ?? Locale.preferredLanguages.first ?? "zh").hasPrefix("zh") }
    static func pick(_ zh: String, _ en: String) -> String { chinese() ? zh : en }
    static var open: String { pick("打开", "Open") }
    static var quickLook: String { pick("快速查看", "Quick Look") }
    static var reveal: String { pick("在访达中显示", "Show in Finder") }
    static var copy: String { pick("拷贝", "Copy") }
    static var copyPath: String { pick("拷贝路径", "Copy Path") }
    static var trash: String { pick("移到废纸篓", "Move to Trash") }
    static var putBack: String { pick("放回原处", "Put Back") }
    static func trashed(_ n: Int) -> String { pick("已移到废纸篓 \(n) 项 · ⌘Z 放回", "Moved \(n) to Trash · ⌘Z to put back") }
    static func restored(_ n: Int) -> String { pick("已放回 \(n) 项", "Put back \(n)") }
    static func failed(_ n: Int, _ why: String) -> String { pick("\(n) 项没办成：\(why)", "\(n) failed: \(why)") }
    static var occupied: String { pick("原处已有同名文件", "a file with that name is already there") }
    static var gone: String { pick("废纸篓里已经没有了", "no longer in the Trash") }
    static var replaced: String { pick("废纸篓里同名的那一项已经换过，不是移进去的那个", "the item with that name in the Trash was replaced; it is not the one moved") }
    static var unknown: String { pick("移进去时没认下这一项，认不出废纸篓里的是不是它", "it was not identified when moved, so the item in the Trash cannot be matched") }
}

enum FileRow {
    // MARK: 打开、显示、拷贝

    /// 回车、双击：用默认 App 打开。返回没打开的那几个（文件不在了）。
    @discardableResult
    static func open(_ urls: [URL]) -> [URL] {
        urls.filter { !FileManager.default.fileExists(atPath: $0.path) || !NSWorkspace.shared.open($0) }
    }

    /// 在访达中显示并选中（文件不在了的显示它所在的文件夹）。
    static func reveal(_ urls: [URL]) {
        let (there, gone) = split(urls)
        if !there.isEmpty { NSWorkspace.shared.activateFileViewerSelecting(there) }
        else if let dir = gone.first?.deletingLastPathComponent(), FileManager.default.fileExists(atPath: dir.path) { NSWorkspace.shared.open(dir) }
    }

    /// ⌘C：文件本身（贴进访达、微信、邮件是文件），另带路径文字（贴进文本框是路径，一行一个）。
    @discardableResult
    static func copy(_ urls: [URL], to pasteboard: NSPasteboard = .general) -> Bool {
        guard !urls.isEmpty else { return false }
        pasteboard.clearContents()
        let ok = pasteboard.writeObjects(urls.map { $0 as NSURL })
        pasteboard.addTypes([.string], owner: nil)
        pasteboard.setString(urls.map(\.path).joined(separator: "\n"), forType: .string)
        return ok
    }

    /// ⌥⌘C：只拷路径文字。
    @discardableResult
    static func copyPaths(_ urls: [URL], to pasteboard: NSPasteboard = .general) -> Bool {
        guard !urls.isEmpty else { return false }
        pasteboard.clearContents()
        return pasteboard.setString(urls.map(\.path).joined(separator: "\n"), forType: .string)
    }

    private static func split(_ urls: [URL]) -> (there: [URL], gone: [URL]) {
        (urls.filter { FileManager.default.fileExists(atPath: $0.path) }, urls.filter { !FileManager.default.fileExists(atPath: $0.path) })
    }

    // MARK: 废纸篓与放回

    /// 认得出“废纸篓里这一项还是不是移进去的那个”：lstat（不跟随替身）的设备号 + inode + 创建时间 + 类型。
    /// 文件内容改了、文件夹里多了少了东西还是它；同名换了一个（删了再建、另存、拷来一份、换成替身）就对不上。抽自 Sift 的 ProductFiles.Identity。
    struct Identity: Hashable, Codable {
        let device: Int32
        let inode: UInt64
        let birthSeconds: Int
        let birthNanoseconds: Int
        let type: UInt16
        init?(_ url: URL) {
            var entry = stat()
            guard lstat(url.path, &entry) == 0 else { return nil }
            device = Int32(entry.st_dev); inode = UInt64(entry.st_ino)
            birthSeconds = Int(entry.st_birthtimespec.tv_sec); birthNanoseconds = Int(entry.st_birthtimespec.tv_nsec)
            type = UInt16(entry.st_mode) & UInt16(S_IFMT)
        }
    }

    /// 移进废纸篓的一项。`identity` 是移进去那一刻废纸篓里这一项是谁，放回前比对。
    struct Moved: Equatable {
        let original: URL
        let trashed: URL
        let identity: Identity?
        /// 现在就认下 `trashed` 那一项（移完马上建；产品自己移的、命令行移的也这样建）。
        init(original: URL, trashed: URL) { self.init(original: original, trashed: trashed, identity: Identity(trashed)) }
        init(original: URL, trashed: URL, identity: Identity?) { self.original = original; self.trashed = trashed; self.identity = identity }
    }
    struct TrashResult {
        var moved: [Moved] = []                      // 这一下移进废纸篓的
        var restored: [URL] = []                     // 这一下放回原处的（⌘Z）
        var failed: [(url: URL, reason: String)] = []
        /// 给状态行的一句：“已移到废纸篓 3 项 · ⌘Z 放回”“已放回 3 项”，办不成的说清几项、为什么
        var summary: String {
            var parts: [String] = []
            if !moved.isEmpty { parts.append(FileRowText.trashed(moved.count)) }
            if !restored.isEmpty { parts.append(FileRowText.restored(restored.count)) }
            if let first = failed.first { parts.append(FileRowText.failed(failed.count, first.reason)) }
            return parts.joined(separator: "；")
        }
    }

    /// 移到废纸篓（和访达的 ⌘⌫ 一样，能在废纸篓里找回）。给了 `undo` 就登记 ⌘Z：放回原处，原处已有同名文件的不覆盖、说清楚。
    /// `done` 在移完时调一次，⌘Z 放回时再调一次（`restored` 有值），产品在里面刷新列表、写状态行。
    /// 移进哪、⌘Z 怎么放回走 `effects.trashItem` / `effects.putBack`（默认真的废纸篓、`FileRow.putBack`）。
    static func trash(_ urls: [URL], undo: UndoManager?, effects: Effects = Effects(), done: @escaping (TrashResult) -> Void) {
        var result = TrashResult()
        for url in urls {
            do {
                if let landed = try effects.trashItem(url) { result.moved.append(Moved(original: url, trashed: landed)) }
            } catch { result.failed.append((url, error.localizedDescription)) }
        }
        if let undo, !result.moved.isEmpty {
            let box = FileRowUndoBox(moved: result.moved, putBack: effects.putBack, done: done)
            undo.registerUndo(withTarget: box, selector: #selector(FileRowUndoBox.putBack(_:)), object: box)
            undo.setActionName(FileRowText.trash)
        }
        done(result)
    }

    /// 真的废纸篓（`Effects` 的默认 `trashItem`）：返回落在废纸篓里的位置（系统没说就是 nil，这一项不登记放回）。
    static func moveToTrash(_ url: URL) throws -> URL? {
        var landed: NSURL?
        try FileManager.default.trashItem(at: url, resultingItemURL: &landed)
        return landed as URL?
    }

    /// 一个文件夹当废纸篓（自检、隔离运行用；不碰本人的废纸篓）：移进去，重名的照访达加“ 2”“ 3”。
    static func folderTrash(_ folder: URL) -> (URL) throws -> URL? {
        { url in
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            let name = url.lastPathComponent, ext = url.pathExtension, base = url.deletingPathExtension().lastPathComponent
            for n in 1...10_000 {
                let target = folder.appendingPathComponent(n == 1 ? name : ext.isEmpty ? "\(base) \(n)" : "\(base) \(n).\(ext)")
                do { try moveExclusive(url, to: target); return target } catch let error as CocoaError where error.code == .fileWriteFileExists { continue }
            }
            throw CocoaError(.fileWriteFileExists, userInfo: [NSFilePathErrorKey: folder.path])
        }
    }

    /// 挪过去，那里已有同名的（连坏掉的替身也算）就不挪：RENAME_EXCL 一步办完，不先查再挪（中间被人放进同名的也不覆盖）。
    /// 跨卷（EXDEV）退回 FileManager.moveItem，它同样不覆盖。原处已有抛 CocoaError(.fileWriteFileExists)。
    static func moveExclusive(_ from: URL, to: URL) throws {
        if renamex_np(from.path, to.path, UInt32(RENAME_EXCL)) == 0 { return }
        let code = errno
        if code == EEXIST { throw CocoaError(.fileWriteFileExists, userInfo: [NSFilePathErrorKey: to.path]) }
        if code == EXDEV {
            guard Identity(to) == nil else { throw CocoaError(.fileWriteFileExists, userInfo: [NSFilePathErrorKey: to.path]) }
            try FileManager.default.moveItem(at: from, to: to)
            return
        }
        throw NSError(domain: NSPOSIXErrorDomain, code: Int(code), userInfo: [NSFilePathErrorKey: from.path])
    }

    /// 从废纸篓放回原处（`Effects` 的默认 `putBack`）。先核对废纸篓里那一项还是移进去的那个（`Identity`），
    /// 换过了、认不出的不放回；原处已有同名的不覆盖。办不成的记进 failed，`reason` 说为什么。
    static func putBack(_ moved: [Moved]) -> TrashResult {
        var result = TrashResult()
        for item in moved {
            guard let now = Identity(item.trashed) else { result.failed.append((item.original, FileRowText.gone)); continue }
            guard let then = item.identity else { result.failed.append((item.original, FileRowText.unknown)); continue }
            guard now == then else { result.failed.append((item.original, FileRowText.replaced)); continue }
            guard Identity(item.original) == nil else { result.failed.append((item.original, FileRowText.occupied)); continue }
            do {
                try FileManager.default.createDirectory(at: item.original.deletingLastPathComponent(), withIntermediateDirectories: true)
                try moveExclusive(item.trashed, to: item.original)
                result.restored.append(item.original)
            } catch let error as CocoaError where error.code == .fileWriteFileExists {
                result.failed.append((item.original, FileRowText.occupied))
            } catch { result.failed.append((item.original, error.localizedDescription)) }
        }
        return result
    }

    // MARK: 右键菜单

    /// 一行能做的事；nil 是分隔线。AppKit 的 `menu(for:)` 和 SwiftUI 的 `FileRowMenu` 都从这一份出。
    /// `key` / `modifiers` 只是菜单上印的键（右键菜单里按它不触发，键由列表自己接）。
    struct Action {
        let id: String
        let title: String
        let key: String
        let modifiers: NSEvent.ModifierFlags
        let run: () -> Void
        /// false = 灰着点不了（产品自己的项：这一行现在办不了）
        var enabled = true
        /// 前面打勾（产品自己的项：现在是哪一种）
        var on = false
        /// 不是 nil = 这一项是子菜单（“放到… ▸”，`FileRow.Action("moveTo", "放到…", submenu: [...])`）：里面的项照样印键、灰显、打勾，
        /// nil 是子菜单里的分隔线，还能再套一层；这一项自己不办事（`run` 不调、不印键），灰着就打不开，里面一项都没有也灰着。
        var submenu: [Action?]? = nil
    }

    /// 一行的几件事实际怎么办。默认是真的：系统默认 App 打开、在访达中显示、写通用剪贴板。
    /// 产品自检换成记录器和私有剪贴板（不开别的 App、不开访达、不碰本人的剪贴板）；
    /// 产品要把“拷贝”（菜单里那项和 ⌘C）换成自己的那份就给 `copy`（Initials：拷“字母 → App”的绑定文字，不拷 App 文件）。
    struct Effects {
        /// 默认的拷贝、拷贝路径写到这块剪贴板
        var pasteboard: NSPasteboard = .general
        var open: ([URL]) -> Void = { _ = FileRow.open($0) }
        var reveal: ([URL]) -> Void = { FileRow.reveal($0) }
        /// nil = 文件本身 + 路径文字（`FileRow.copy`，写到 `pasteboard`）
        var copy: (([URL]) -> Void)? = nil
        /// nil = 路径文字（`FileRow.copyPaths`，写到 `pasteboard`）
        var copyPaths: (([URL]) -> Void)? = nil
        /// 移进废纸篓这一步：返回落在哪（nil = 系统没说，不登记放回）。默认真的废纸篓；自检、隔离运行给 `FileRow.folderTrash(目录)`。
        var trashItem: (URL) throws -> URL? = { try FileRow.moveToTrash($0) }
        /// ⌘Z 放回这一步。默认 `FileRow.putBack`（先核对还是不是移进去的那一项）；产品有自己的放回（Sift 带回执、命令行也能放回）就换成自己的。
        var putBack: ([FileRow.Moved]) -> FileRow.TrashResult = { FileRow.putBack($0) }

        func copyFiles(_ urls: [URL]) { if let copy { copy(urls) } else { FileRow.copy(urls, to: pasteboard) } }
        func copyPathText(_ urls: [URL]) { if let copyPaths { copyPaths(urls) } else { FileRow.copyPaths(urls, to: pasteboard) } }
    }

    /// `preview`、`trash` 不给就没有那一项（这一页不让删就别给）。`extra` 是产品自己的项，排在系统那几项后面、分隔线隔开
    /// （nil 是组内的分隔线；头尾和连着的分隔线会收掉）。没有文件就是空的（产品自己的项也不出，非文件的行产品自己出菜单）。
    static func actions(for urls: [URL], preview: (() -> Void)? = nil, trash: (([URL]) -> Void)? = nil,
                        extra: [Action?] = [], effects: Effects = Effects()) -> [Action?] {
        guard !urls.isEmpty else { return [] }
        var list: [Action?] = [Action(id: "open", title: FileRowText.open, key: "", modifiers: [], run: { effects.open(urls) })]
        if let preview { list.append(Action(id: "quickLook", title: FileRowText.quickLook, key: "", modifiers: [], run: preview)) }
        list.append(Action(id: "reveal", title: FileRowText.reveal, key: "", modifiers: [], run: { effects.reveal(urls) }))
        list.append(nil)
        list.append(Action(id: "copy", title: FileRowText.copy, key: "", modifiers: [], run: { effects.copyFiles(urls) }))
        list.append(Action(id: "copyPath", title: FileRowText.copyPath, key: "", modifiers: [], run: { effects.copyPathText(urls) }))
        if let trash {
            list.append(nil)
            list.append(Action(id: "trash", title: FileRowText.trash, key: "", modifiers: [], run: { trash(urls) }))
        }
        let own = tidy(extra)
        if !own.isEmpty { list.append(nil); list += own }
        return list
    }

    /// 分隔线收拾干净：去掉头尾的、连着的只留一条（子菜单里面也一样）。
    static func tidy(_ items: [Action?]) -> [Action?] {
        var out: [Action?] = []
        for var item in items where item != nil || (out.last ?? nil) != nil {
            if let inner = item?.submenu { item?.submenu = tidy(inner) }
            out.append(item)
        }
        while let last = out.last, last == nil { out.removeLast() }
        return out
    }

    /// 菜单上印的键：“⌘R”“⌥⌘C”“⇧⌘G”“⌘⌫”“↩”这样写（修饰键在前），认不出来的就不印。
    static func shortcut(_ text: String) -> (key: String, modifiers: NSEvent.ModifierFlags) {
        var mods: NSEvent.ModifierFlags = []
        var rest = Substring(text.trimmingCharacters(in: .whitespaces))
        let marks: [Character: NSEvent.ModifierFlags] = ["⌘": .command, "⌥": .option, "⌃": .control, "⇧": .shift]
        while rest.count > 1, let first = rest.first, let flag = marks[first] { mods.insert(flag); rest = rest.dropFirst() }
        let named: [String: String] = ["⌫": "\u{8}", "⌦": "\u{7f}", "↩": "\r", "⏎": "\r", "⎋": "\u{1b}", "⇥": "\t", "␣": " ",
                                       "↑": "\u{F700}", "↓": "\u{F701}", "←": "\u{F702}", "→": "\u{F703}"]
        let key = String(rest)
        if let special = named[key] { return (special, mods) }
        guard key.count == 1, let ch = key.first, !ch.isWhitespace, marks[ch] == nil else { return ("", []) }
        return (key.lowercased(), mods)
    }

    /// 右键菜单（AppKit）：每次弹出时按 `urls()` 现取（右键点的那行不在选中里，就是点的那行，照访达）。
    /// `extra` 也在弹出时现取，参数是这一下作用到的那几个文件。
    static func menu(for urls: @escaping () -> [URL], preview: (() -> Void)? = nil, trash: (([URL]) -> Void)? = nil,
                     extra: (([URL]) -> [Action?])? = nil, effects: Effects = Effects()) -> NSMenu {
        let menu = NSMenu()
        let filler = FileRowMenuFiller(urls: urls, preview: preview, trash: trash, extra: extra, effects: effects)
        menu.delegate = filler
        objc_setAssociatedObject(menu, &fillerKey, filler, .OBJC_ASSOCIATION_RETAIN_NONATOMIC)
        return menu
    }

    /// 一份现成的项做成菜单（不是文件的行：产品自己的几项，比如网页上一段文字、一条意见）。nil 是分隔线。
    static func menu(items: [Action?]) -> NSMenu {
        let menu = NSMenu()
        let filler = FileRowMenuFiller(fixed: tidy(items))
        menu.delegate = filler
        objc_setAssociatedObject(menu, &fillerKey, filler, .OBJC_ASSOCIATION_RETAIN_NONATOMIC)
        return menu
    }
    private static var fillerKey = 0

    // MARK: 键盘

    /// 列表 keyDown 里先过这一道：回车打开、⌘C 拷贝、⌥⌘C 拷路径、⌘R 在访达中显示、空格预览、⌘⌫ 移到废纸篓。
    /// 处理了返回 true。`preview`、`trash` 不给就不接那个键（留给产品自己）。文本框有焦点时别调它。`effects` 同 `actions`。
    /// `reveal: false`：⌘R 不接、返回 false 交回产品（⌘R 是刷新的款：Lintel、Podium），右键菜单里的“在访达中显示”照旧；同网页桥的 reveal: false。
    static func handleKey(_ event: NSEvent, urls: [URL], preview: (() -> Void)? = nil, trash: (([URL]) -> Void)? = nil,
                          reveal: Bool = true, effects: Effects = Effects()) -> Bool {
        guard event.type == .keyDown, !urls.isEmpty else { return false }
        let mods = event.modifierFlags.intersection([.command, .option, .control, .shift])
        let key = event.charactersIgnoringModifiers?.lowercased() ?? ""
        switch (event.keyCode, mods) {
        case (36, []), (76, []): effects.open(urls); return true                 // 回车、小键盘回车
        case (49, []): guard let preview else { return false }; preview(); return true   // 空格
        case (51, [.command]): guard let trash else { return false }; trash(urls); return true   // ⌘⌫
        default: break
        }
        switch (key, mods) {
        case ("c", [.command]): effects.copyFiles(urls); return true
        case ("c", [.command, .option]): effects.copyPathText(urls); return true
        case ("r", [.command]): guard reveal else { return false }; effects.reveal(urls); return true
        default: return false
        }
    }

    // MARK: 拖出去

    /// 表格、集合视图的拖出：`tableView(_:pasteboardWriterForRow:)` 返回它，拖到访达、微信、邮件是原件。
    static func dragWriter(_ url: URL) -> NSPasteboardWriting { url as NSURL }

    /// SwiftUI 的 `.onDrag { FileRow.provider(url) }`
    static func provider(_ url: URL) -> NSItemProvider { NSItemProvider(contentsOf: url) ?? NSItemProvider(object: url as NSURL) }

    /// 自己画的视图：在 mouseDragged 里调，拖的是这几个文件（图标是系统给这个文件的图标）。
    @discardableResult
    static func beginDrag(_ urls: [URL], from view: NSView, event: NSEvent, source: NSDraggingSource) -> NSDraggingSession? {
        guard !urls.isEmpty else { return nil }
        let at = view.convert(event.locationInWindow, from: nil)
        let items = urls.enumerated().map { index, url -> NSDraggingItem in
            let item = NSDraggingItem(pasteboardWriter: url as NSURL)
            let icon = NSWorkspace.shared.icon(forFile: url.path)
            icon.size = NSSize(width: 48, height: 48)
            let offset = CGFloat(min(index, 4)) * 6
            item.setDraggingFrame(NSRect(x: at.x - 24 + offset, y: at.y - 24 - offset, width: 48, height: 48), contents: icon)
            return item
        }
        return view.beginDraggingSession(with: items, event: event, source: source)
    }

    // MARK: 自检

    /// 产品自检里并入：在临时目录里真移、⌘Z 真放回、同名不覆盖、换过的不放回；拷贝写的是文件和路径；菜单项和键。
    /// 废纸篓是临时目录里的一个文件夹（`folderTrash`），全程不碰本人的废纸篓；用私有剪贴板，不碰通用剪贴板。
    /// `parent`：在哪个目录下建临时目录（产品的隔离目录）；不给就是系统临时目录。跑完删掉。
    static func selfTest(in parent: URL? = nil) -> [String: Bool] {
        var checks: [String: Bool] = [:]
        let fm = FileManager.default
        let dir = (parent ?? fm.temporaryDirectory)
            .appendingPathComponent("FileRow-selftest-\(ProcessInfo.processInfo.processIdentifier)-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: dir) }
        let bin = dir.appendingPathComponent("废纸篓", isDirectory: true)
        let sandbox = Effects(trashItem: folderTrash(bin))
        let a = dir.appendingPathComponent("报告 一.txt"), b = dir.appendingPathComponent("b.txt"), ghost = dir.appendingPathComponent("不在.txt")
        try? Data("a".utf8).write(to: a); try? Data("b".utf8).write(to: b)
        var landedAt: [URL] = []   // 这一轮所有移进去的落点：都得在 bin 里

        let pb = NSPasteboard(name: .init("filerow.selftest.\(ProcessInfo.processInfo.processIdentifier)"))
        defer { pb.releaseGlobally() }
        let copied = copy([a, b], to: pb)
        let files = (pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]) ?? []
        checks["fileRow.copyFiles"] = copied && files.map(\.path) == [a.path, b.path]
        checks["fileRow.copyAlsoText"] = pb.string(forType: .string) == a.path + "\n" + b.path
        copyPaths([a], to: pb)
        checks["fileRow.copyPathOnly"] = pb.string(forType: .string) == a.path
            && ((pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]) ?? []).isEmpty
        checks["fileRow.copyNothing"] = !copy([], to: pb)

        let undo = UndoManager()
        undo.groupsByEvent = false
        var seen: [TrashResult] = []
        undo.beginUndoGrouping()
        trash([a, ghost], undo: undo, effects: sandbox) { seen.append($0) }
        undo.endUndoGrouping()
        let first = seen.first
        landedAt += first?.moved.map(\.trashed) ?? []
        checks["fileRow.trashMoves"] = first?.moved.count == 1 && first?.moved.first?.original == a && !fm.fileExists(atPath: a.path)
            && first.map { fm.fileExists(atPath: $0.moved[0].trashed.path) } == true
        checks["fileRow.trashReportsFailure"] = first?.failed.count == 1 && first?.failed.first?.url == ghost
        checks["fileRow.trashSummary"] = first?.summary.contains("1") == true && first?.summary.contains("⌘Z") == true
        checks["fileRow.undoRegistered"] = undo.canUndo && undo.undoActionName == FileRowText.trash
        undo.undo()
        checks["fileRow.undoPutsBack"] = seen.count == 2 && seen.last?.restored == [a] && fm.fileExists(atPath: a.path)
            && (try? String(contentsOf: a, encoding: .utf8)) == "a"

        // 原处已有同名文件：不覆盖
        var again: [TrashResult] = []
        trash([b], undo: nil, effects: sandbox) { again.append($0) }
        landedAt += again.first?.moved.map(\.trashed) ?? []
        try? Data("新的".utf8).write(to: b)
        let back = again.first.map { putBack($0.moved) }
        checks["fileRow.putBackKeepsNewFile"] = back?.restored.isEmpty == true && back?.failed.first?.reason == FileRowText.occupied
            && (try? String(contentsOf: b, encoding: .utf8)) == "新的"
        if let leftover = again.first?.moved.first?.trashed { try? fm.removeItem(at: leftover) }
        checks["fileRow.putBackGone"] = putBack([Moved(original: ghost, trashed: dir.appendingPathComponent("没有"))]).failed.first?.reason == FileRowText.gone

        // ⌘Z 前核对废纸篓里那一项还是不是移进去的那个：同名换过了（删了再建）不放回，换上来的那个留在废纸篓、原处不出东西
        let c = dir.appendingPathComponent("c.txt")
        try? Data("c".utf8).write(to: c)
        var swapped: [TrashResult] = []
        let swapUndo = UndoManager()
        swapUndo.groupsByEvent = false
        swapUndo.beginUndoGrouping()
        trash([c], undo: swapUndo, effects: sandbox) { swapped.append($0) }
        swapUndo.endUndoGrouping()
        let inBin = swapped.first?.moved.first?.trashed
        landedAt += inBin.map { [$0] } ?? []
        if let inBin { try? fm.removeItem(at: inBin); try? Data("别人的".utf8).write(to: inBin) }
        swapUndo.undo()
        checks["fileRow.putBackRefusesReplaced"] = swapped.count == 2 && swapped.last?.restored.isEmpty == true
            && swapped.last?.failed.first?.reason == FileRowText.replaced && !fm.fileExists(atPath: c.path)
            && inBin.map { (try? String(contentsOf: $0, encoding: .utf8)) == "别人的" } == true
            && swapped.last?.summary.contains(FileRowText.replaced) == true
        // 还是那一项：废纸篓里改了内容（同一个 inode）、文件夹里多了东西，照样放回
        let d = dir.appendingPathComponent("d.txt"), folder = dir.appendingPathComponent("一个文件夹", isDirectory: true)
        try? Data("d".utf8).write(to: d)
        try? fm.createDirectory(at: folder, withIntermediateDirectories: true)
        try? Data("里".utf8).write(to: folder.appendingPathComponent("里面.txt"))
        var same: [TrashResult] = []
        trash([d, folder], undo: nil, effects: sandbox) { same.append($0) }
        landedAt += same.first?.moved.map(\.trashed) ?? []
        if let moved = same.first?.moved, moved.count == 2 {
            if let handle = try? FileHandle(forWritingTo: moved[0].trashed) { handle.seekToEndOfFile(); handle.write(Data("+".utf8)); try? handle.close() }
            try? Data("新".utf8).write(to: moved[1].trashed.appendingPathComponent("后来.txt"))
        }
        let sameBack = same.first.map { putBack($0.moved) }
        checks["fileRow.putBackSameItemEdited"] = sameBack?.restored.count == 2 && sameBack?.failed.isEmpty == true
            && (try? String(contentsOf: d, encoding: .utf8)) == "d+" && fm.fileExists(atPath: folder.appendingPathComponent("后来.txt").path)
        // 没认下的不放回；原处是坏掉的替身也算有同名的（RENAME_EXCL），不覆盖
        let e = dir.appendingPathComponent("e.txt")
        try? Data("e".utf8).write(to: e)
        var unnamed: [TrashResult] = []
        trash([e], undo: nil, effects: sandbox) { unnamed.append($0) }
        landedAt += unnamed.first?.moved.map(\.trashed) ?? []
        if let item = unnamed.first?.moved.first {
            checks["fileRow.putBackUnknown"] = putBack([Moved(original: item.original, trashed: item.trashed, identity: nil)]).failed.first?.reason == FileRowText.unknown
                && !fm.fileExists(atPath: e.path)
            try? fm.createSymbolicLink(atPath: e.path, withDestinationPath: dir.appendingPathComponent("指向没有").path)
            let dangling = putBack([item])
            checks["fileRow.putBackKeepsDanglingLink"] = dangling.failed.first?.reason == FileRowText.occupied
                && (try? fm.destinationOfSymbolicLink(atPath: e.path)) != nil && fm.fileExists(atPath: item.trashed.path)
        } else {
            checks["fileRow.putBackUnknown"] = false; checks["fileRow.putBackKeepsDanglingLink"] = false
        }
        // 当废纸篓的文件夹：重名的照访达加“ 2”；⌘Z 走移进去时那份注入的放回
        let f1 = dir.appendingPathComponent("同名.txt"), sub = dir.appendingPathComponent("另一处", isDirectory: true), f2 = sub.appendingPathComponent("同名.txt")
        try? fm.createDirectory(at: sub, withIntermediateDirectories: true)
        try? Data("1".utf8).write(to: f1); try? Data("2".utf8).write(to: f2)
        var handed: [[Moved]] = [], twice: [TrashResult] = []
        let ownBack = Effects(trashItem: folderTrash(bin), putBack: { moved in handed.append(moved); return TrashResult(restored: moved.map(\.original)) })
        let ownUndo = UndoManager()
        ownUndo.groupsByEvent = false
        ownUndo.beginUndoGrouping()
        trash([f1, f2], undo: ownUndo, effects: ownBack) { twice.append($0) }
        ownUndo.endUndoGrouping()
        landedAt += twice.first?.moved.map(\.trashed) ?? []
        checks["fileRow.folderTrashNames"] = twice.first?.moved.map(\.trashed.lastPathComponent) == ["同名.txt", "同名 2.txt"]
            && twice.first?.moved.allSatisfy { $0.identity != nil } == true
        ownUndo.undo()
        checks["fileRow.putBackInjected"] = handed.count == 1 && handed.first == twice.first?.moved && twice.last?.restored == [f1, f2]
            && !fm.fileExists(atPath: f1.path)   // 注入的那份只是记下，没真放回
        // 这一轮移进去的全在当废纸篓的那个文件夹里（没碰本人的废纸篓）
        checks["fileRow.selfTestStaysOutOfTrash"] = !landedAt.isEmpty && landedAt.allSatisfy { $0.standardizedFileURL.path.hasPrefix(bin.standardizedFileURL.path + "/") }

        var previewed = 0, trashed: [URL] = []
        let full = actions(for: [a], preview: { previewed += 1 }, trash: { trashed = $0 })
        checks["fileRow.menuOrder"] = full.map { $0?.id ?? "-" } == ["open", "quickLook", "reveal", "-", "copy", "copyPath", "-", "trash"]
        checks["fileRow.menuReadOnly"] = actions(for: [a]).map { $0?.id ?? "-" } == ["open", "reveal", "-", "copy", "copyPath"]
        checks["fileRow.menuEmpty"] = actions(for: []).isEmpty
        let menu = FileRow.menu(for: { [a] }, preview: { previewed += 1 }, trash: { trashed = $0 })
        menu.delegate?.menuNeedsUpdate?(menu)
        checks["fileRow.menuFillsOnOpen"] = menu.items.count == 8 && menu.items[3].isSeparatorItem && menu.items[1].title == FileRowText.quickLook
        if menu.items.count == 8 { _ = menu.items[1].target?.perform(menu.items[1].action, with: menu.items[1]) }
        checks["fileRow.menuRuns"] = previewed == 1

        func key(_ code: UInt16, _ chars: String, _ mods: NSEvent.ModifierFlags = []) -> NSEvent? {
            NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: mods, timestamp: 0, windowNumber: 0, context: nil,
                             characters: chars, charactersIgnoringModifiers: chars, isARepeat: false, keyCode: code)
        }
        let space = key(49, " "), cmdDelete = key(51, "\u{7f}", [.command]), plainDelete = key(51, "\u{7f}"), letter = key(0, "a")
        checks["fileRow.keySpacePreviews"] = space.map { handleKey($0, urls: [a], preview: { previewed += 1 }) } == true && previewed == 2
        checks["fileRow.keySpaceLeftAlone"] = space.map { handleKey($0, urls: [a]) } == false
        checks["fileRow.keyCommandDelete"] = cmdDelete.map { handleKey($0, urls: [a], trash: { trashed = $0 }) } == true && trashed == [a]
        checks["fileRow.keyPlainDeleteNotOurs"] = plainDelete.map { handleKey($0, urls: [a], trash: { _ in trashed = [] }) } == false && trashed == [a]
        checks["fileRow.keyLettersNotOurs"] = letter.map { handleKey($0, urls: [a], preview: {}, trash: { _ in }) } == false
        checks["fileRow.keyNoSelection"] = space.map { handleKey($0, urls: [], preview: { previewed += 1 }) } == false && previewed == 2
        checks["fileRow.dragIsTheFile"] = (dragWriter(a) as? NSURL)?.isFileURL == true && provider(a).registeredTypeIdentifiers.contains { UTType($0)?.conforms(to: .fileURL) == true || UTType($0)?.conforms(to: .data) == true }

        // 产品自己的项：排在系统那几项后面、分隔线隔开；头尾、连着的分隔线收掉；没有文件就不出
        var own: [URL] = []
        let extra: [Action?] = [nil, Action("recheck", "重新体检") { own = [a] }, nil, nil, Action("copyID", "复制编号", key: "⌥⌘C") {}, nil]
        checks["fileRow.extraAfterSystemItems"] = actions(for: [a], extra: extra).map { $0?.id ?? "-" }
            == ["open", "reveal", "-", "copy", "copyPath", "-", "recheck", "-", "copyID"]
        checks["fileRow.extraNeedsFiles"] = actions(for: [], extra: extra).isEmpty && actions(for: [a], extra: [nil, nil]).count == 5
        var asked: [URL] = []
        let ownMenu = FileRow.menu(for: { [a, b] }, extra: { urls in
            asked = urls
            return [Action("recheck", "重新体检") { own = urls }, Action("look", "看文字", key: "⇧⌘L", enabled: false) { own = [ghost] }, Action("mode", "按年份", on: true) {}]
        })
        ownMenu.delegate?.menuNeedsUpdate?(ownMenu)
        let titles = ownMenu.items.map { $0.isSeparatorItem ? "-" : $0.title }
        let filler = ownMenu.delegate as? FileRowMenuFiller
        let look = ownMenu.items.first { $0.identifier?.rawValue == "fileRow.look" }
        let mode = ownMenu.items.first { $0.identifier?.rawValue == "fileRow.mode" }
        checks["fileRow.menuExtraFillsOnOpen"] = asked == [a, b] && titles.suffix(4) == ["-", "重新体检", "看文字", "按年份"]
            && look.map { filler?.validateMenuItem($0) == false && $0.keyEquivalent == "l" && $0.keyEquivalentModifierMask == [.shift, .command] } == true
            && mode?.state == .on && ownMenu.items.first { $0.identifier?.rawValue == "fileRow.recheck" }.map { filler?.validateMenuItem($0) } == true
        if let recheck = ownMenu.items.first(where: { $0.identifier?.rawValue == "fileRow.recheck" }) { _ = recheck.target?.perform(recheck.action, with: recheck) }
        if let look { own = []; _ = look.target?.perform(look.action, with: look) }   // 灰着的那项点了也不办
        checks["fileRow.menuExtraDisabledIsQuiet"] = own.isEmpty
        own = []
        if let recheck = ownMenu.items.first(where: { $0.identifier?.rawValue == "fileRow.recheck" }) { _ = recheck.target?.perform(recheck.action, with: recheck) }
        checks["fileRow.menuExtraRunsWithUrls"] = own == [a, b]
        let printed = [shortcut("⌥⌘C"), shortcut("⌘⌫"), shortcut("⇧⌘G"), shortcut("↩"), shortcut(""), shortcut("⌘"), shortcut("⌘ab")]
        checks["fileRow.shortcutPrinted"] = printed[0].key == "c" && printed[0].modifiers == [.option, .command]
            && printed[1].key == "\u{8}" && printed[1].modifiers == .command && printed[2].key == "g" && printed[2].modifiers == [.shift, .command]
            && printed[3].key == "\r" && printed[3].modifiers.isEmpty && printed[4].key.isEmpty && printed[5].key.isEmpty && printed[6].key.isEmpty

        // 实际怎么办可以换：自检不开别的 App、不开访达、不碰本人的剪贴板；“拷贝”可换成产品自己的那份
        var opened: [URL] = [], revealed: [URL] = [], ownCopy: [URL] = []
        let recorded = Effects(pasteboard: pb, open: { opened = $0 }, reveal: { revealed = $0 })
        pb.clearContents()
        for action in actions(for: [b], effects: recorded).compactMap({ $0 }) where ["open", "reveal", "copy"].contains(action.id) { action.run() }
        let onBoard = (pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]) ?? []
        checks["fileRow.effectsInjected"] = opened == [b] && revealed == [b] && onBoard.map(\.path) == [b.path]
        let before = pb.changeCount
        let replaced = Effects(pasteboard: pb, open: { _ in }, reveal: { _ in }, copy: { ownCopy = $0 })
        actions(for: [a], effects: replaced).compactMap { $0 }.first { $0.id == "copy" }?.run()
        checks["fileRow.copyReplaced"] = ownCopy == [a] && pb.changeCount == before
        opened = []; revealed = []; ownCopy = []
        let enter = key(36, "\r"), cmdR = key(15, "r", [.command]), cmdC = key(8, "c", [.command]), optCmdC = key(8, "c", [.command, .option])
        let keyed = [enter, cmdR, cmdC].map { $0.map { handleKey($0, urls: [a], effects: replaced) } }
        checks["fileRow.keysUseEffects"] = keyed == [true, true, true] && ownCopy == [a] && pb.changeCount == before
            && optCmdC.map { handleKey($0, urls: [b], effects: recorded) } == true && pb.string(forType: .string) == b.path
        // ⌘R 是产品自己的（刷新）：reveal: false 不接、交回产品；别的键照旧；右键菜单里“在访达中显示”还在
        revealed = []; opened = []
        let shut = [cmdR, enter].map { $0.map { handleKey($0, urls: [a], reveal: false, effects: recorded) } }
        let menuStill = actions(for: [a], effects: recorded).compactMap { $0 }.first { $0.id == "reveal" }
        menuStill?.run()
        checks["fileRow.keyRevealOff"] = shut == [false, true] && opened == [a] && revealed == [a] && menuStill != nil
            && cmdR.map { handleKey($0, urls: [b], effects: recorded) } == true && revealed == [b]

        // 子菜单（浙水清源整理台“放到… ▸”那 30 个点）：挂在那一项上、不摊到外面一层；里面照样印键、灰显、打勾，头尾和连着的分隔线收掉，
        // 还能再套一层；选中办的是里面那一项，子菜单那一项自己不办事；灰着、里面一项都没有的打不开；不是文件的行（menu(items:)）也一样
        var placed: [String] = []
        let points: [Action?] = [nil, Action("p1", "一号点") { placed.append("p1") }, nil, nil,
                                 Action("p2", "二号点", key: "⌘2", enabled: false) { placed.append("p2") },
                                 Action("p3", "三号点", on: true) { placed.append("p3") },
                                 Action("deeper", "更多", submenu: [Action("p4", "四号点", key: "⇧⌘4") { placed.append("p4") }]), nil]
        let nested = FileRow.menu(for: { [a] }, extra: { _ in
            [Action("moveTo", "放到…", submenu: points), Action("none", "空的", submenu: [nil, nil]),
             Action("off", "停用的", enabled: false, submenu: [Action("p9", "九号点") { placed.append("p9") }])]
        })
        nested.delegate?.menuNeedsUpdate?(nested)
        let nestedFiller = nested.delegate as? FileRowMenuFiller
        let pick = { (m: NSMenu?, id: String) in m?.items.first { $0.identifier?.rawValue == "fileRow." + id } }
        let lit = { (i: NSMenuItem?) in i.flatMap { nestedFiller?.validateMenuItem($0) } }
        let moveTo = pick(nested, "moveTo"), inner = moveTo?.submenu, deeper = pick(inner, "deeper")?.submenu
        let p2 = pick(inner, "p2"), p4 = pick(deeper, "p4")
        checks["fileRow.submenuBuilt"] = inner.map { $0.items.map { $0.isSeparatorItem ? "-" : $0.title } } == ["一号点", "-", "二号点", "三号点", "更多"]
            && moveTo?.keyEquivalent == "" && lit(moveTo) == true && pick(nested, "p1") == nil
            && nested.items.map { $0.isSeparatorItem ? "-" : $0.title }.suffix(4) == ["-", "放到…", "空的", "停用的"]
        checks["fileRow.submenuMarks"] = lit(p2) == false && p2?.keyEquivalent == "2" && p2?.keyEquivalentModifierMask == .command
            && pick(inner, "p3")?.state == .on && pick(inner, "p1")?.state == .off && lit(pick(inner, "p1")) == true
            && lit(p4) == true && p4?.keyEquivalent == "4" && p4?.keyEquivalentModifierMask == [.shift, .command]
        for one in [pick(inner, "p1"), p2, pick(inner, "p3"), p4, moveTo, pick(inner, "deeper")].compactMap({ $0 }) {
            _ = one.target?.perform(one.action, with: one)
        }
        checks["fileRow.submenuRuns"] = placed == ["p1", "p3", "p4"]
        checks["fileRow.submenuGreyWhenEmptyOrOff"] = lit(pick(nested, "none")) == false && pick(nested, "none")?.submenu?.items.isEmpty == true
            && lit(pick(nested, "off")) == false && pick(pick(nested, "off")?.submenu, "p9") != nil
        let loose = FileRow.menu(items: [nil, Action("moveTo", "放到…", submenu: [Action("p1", "一号点") { placed.append("loose") }, nil]), nil])
        loose.delegate?.menuNeedsUpdate?(loose)
        if let one = pick(pick(loose, "moveTo")?.submenu, "p1") { _ = one.target?.perform(one.action, with: one) }
        checks["fileRow.submenuInItemsMenu"] = loose.items.count == 1 && pick(loose, "moveTo")?.submenu?.items.count == 1 && placed.last == "loose"
        return checks
    }
}

/// ⌘Z 放回：UndoManager 留着它（不用带闭包的泛型 registerUndo，见 BatchList 的同一条注）。放回以后不登记重做。
/// 放回这一步走移进去时那份 `Effects.putBack`。
final class FileRowUndoBox: NSObject {
    let moved: [FileRow.Moved]
    let restore: ([FileRow.Moved]) -> FileRow.TrashResult
    let done: (FileRow.TrashResult) -> Void
    init(moved: [FileRow.Moved], putBack: @escaping ([FileRow.Moved]) -> FileRow.TrashResult = { FileRow.putBack($0) },
         done: @escaping (FileRow.TrashResult) -> Void) { self.moved = moved; self.restore = putBack; self.done = done }
    @objc func putBack(_ sender: Any?) { done(restore(moved)) }
}

final class FileRowMenuFiller: NSObject, NSMenuDelegate, NSMenuItemValidation {
    let urls: () -> [URL]
    let preview: (() -> Void)?
    let trash: (([URL]) -> Void)?
    let extra: (([URL]) -> [FileRow.Action?])?
    let effects: FileRow.Effects
    /// 现成的一份（`FileRow.menu(items:)`）：不按文件现取
    let fixed: [FileRow.Action?]?
    /// 这一下弹出的每一项（连子菜单里的，按搭的先后）；菜单项的 tag 是这里的序号
    private var actions: [FileRow.Action] = []
    init(urls: @escaping () -> [URL], preview: (() -> Void)?, trash: (([URL]) -> Void)?,
         extra: (([URL]) -> [FileRow.Action?])? = nil, effects: FileRow.Effects = FileRow.Effects()) {
        self.urls = urls; self.preview = preview; self.trash = trash; self.extra = extra; self.effects = effects; self.fixed = nil
    }
    init(fixed: [FileRow.Action?]) {
        self.urls = { [] }; self.preview = nil; self.trash = nil; self.extra = nil; self.effects = FileRow.Effects(); self.fixed = fixed
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let list: [FileRow.Action?]
        if let fixed { list = fixed } else {
            let now = urls()
            list = FileRow.actions(for: now, preview: preview, trash: trash, extra: now.isEmpty ? [] : extra?(now) ?? [], effects: effects)
        }
        actions = []
        fill(menu, with: list)
    }

    /// 一层一层搭：子菜单是挂在那一项上的 NSMenu（弹出时一起搭好），里面的项同样以这里为 target
    private func fill(_ menu: NSMenu, with list: [FileRow.Action?]) {
        for action in list {
            guard let action else { menu.addItem(.separator()); continue }
            let key = action.submenu == nil ? action.key : ""
            let item = NSMenuItem(title: action.title, action: #selector(run(_:)), keyEquivalent: key)
            item.keyEquivalentModifierMask = key.isEmpty ? [] : action.modifiers
            item.target = self; item.tag = actions.count
            actions.append(action)
            item.state = action.on ? .on : .off
            item.identifier = NSUserInterfaceItemIdentifier("fileRow.\(action.id)")
            if let inner = action.submenu {
                let sub = NSMenu(title: action.title)
                fill(sub, with: inner)
                item.submenu = sub
            }
            menu.addItem(item)
        }
    }

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        guard actions.indices.contains(item.tag) else { return true }
        let action = actions[item.tag]
        if let inner = action.submenu { return action.enabled && inner.contains { $0 != nil } }
        return action.enabled
    }

    @objc func run(_ sender: NSMenuItem) {
        guard actions.indices.contains(sender.tag) else { return }
        let action = actions[sender.tag]
        guard action.enabled, action.submenu == nil else { return }
        action.run()
    }
}

extension FileRow.Action {
    /// 产品自己的一项：`FileRow.Action("recheck", "重新体检") { … }`。`key` 是菜单上印的键（“⌘R”“⌥⌘C”，见 `FileRow.shortcut`）。
    init(_ id: String, _ title: String, key: String = "", enabled: Bool = true, on: Bool = false, run: @escaping () -> Void) {
        let shown = FileRow.shortcut(key)
        self.init(id: id, title: title, key: shown.key, modifiers: shown.modifiers, run: run, enabled: enabled, on: on)
    }

    /// 产品自己的一个子菜单：`FileRow.Action("moveTo", "放到…", submenu: 各个点.map { p in FileRow.Action("point:\(p.id)", p.name, on: p == 现在的) { 放到(p) } })`。
    /// 里面的项和外面一样（印键、灰显、打勾、nil 是分隔线、还能再套一层）；`enabled: false` 或里面一项都没有时灰着打不开。
    init(_ id: String, _ title: String, enabled: Bool = true, on: Bool = false, submenu: [FileRow.Action?]) {
        self.init(id: id, title: title, key: "", modifiers: [], run: {}, enabled: enabled, on: on, submenu: submenu)
    }
}

/// SwiftUI 的右键菜单内容：`.contextMenu { FileRowMenu(urls: urls, preview: { … }, trash: { … }) }`
/// 产品自己的项给 `extra`（排在系统那几项后面，带 `submenu` 的是子菜单），换掉实际怎么办给 `effects`（同 `FileRow.actions`）。
struct FileRowMenu: View {
    let urls: [URL]
    var preview: (() -> Void)?
    var trash: (([URL]) -> Void)?
    var extra: [FileRow.Action?] = []
    var effects = FileRow.Effects()

    var body: some View {
        FileRowMenuItems(list: FileRow.actions(for: urls, preview: preview, trash: trash, extra: extra, effects: effects))
    }
}

/// 一层菜单项（`FileRowMenu` 和子菜单里面都用它）：灰着的 `.disabled`，打勾的是 `Toggle`，带 `submenu` 的是 SwiftUI `Menu`。
/// 和 AppKit 那份一样，子菜单那一项自己不办事，灰着或里面一项都没有就打不开（这边是一个灰着的项，不带箭头）。
struct FileRowMenuItems: View {
    let list: [FileRow.Action?]

    var body: some View {
        ForEach(Array(list.enumerated()), id: \.offset) { _, action in
            if let action {
                if let inner = action.submenu {
                    if action.enabled && inner.contains(where: { $0 != nil }) {
                        SwiftUI.Menu { FileRowMenuItems(list: inner) } label: { SwiftUI.Text(action.title) }
                            .accessibilityIdentifier("fileRow.\(action.id)")
                    } else {
                        // 右键菜单里的 Menu 加 .disabled 只灰里面的项、它自己照样打得开（macOS 27.3 实测，SwiftUI 的菜单不走自动灰显）：
                        // 灰着、空着的子菜单就出一个灰着的项
                        Button(action.title) {}.disabled(true).accessibilityIdentifier("fileRow.\(action.id)")
                    }
                } else if action.on {
                    Toggle(action.title, isOn: SwiftUI.Binding(get: { true }, set: { _ in action.run() }))
                        .disabled(!action.enabled).accessibilityIdentifier("fileRow.\(action.id)")
                } else {
                    Button(action.title, action: action.run).disabled(!action.enabled).accessibilityIdentifier("fileRow.\(action.id)")
                }
            } else {
                Divider()
            }
        }
    }
}
