import AppKit
import SiftCore

/// One background walk of the Rust core (core/src/space.rs, the same as `sift space`).
/// Freed (cancelled and joined) when the last reference goes away.
final class SpaceJob {
    private let raw: OpaquePointer

    init?(path: String) {
        guard let raw = path.withCString({ sift_space_start($0) }) else { return nil }
        self.raw = raw
    }

    deinit { sift_space_free(raw) }

    func cancel() { sift_space_cancel(raw) }

    func poll() -> [String: Any] { Self.object(sift_space_poll(raw)) ?? [:] }

    /// One folder with its items, or nil while running or when it was not kept.
    func level(_ path: String) -> [String: Any]? { Self.object(path.withCString { sift_space_level(raw, $0, 0) }) }

    private static func object(_ c: UnsafeMutablePointer<CChar>?) -> [String: Any]? {
        guard let c else { return nil }
        defer { sift_string_free(c) }
        let text = String(cString: c)
        return (try? JSONSerialization.jsonObject(with: Data(text.utf8))) as? [String: Any]
    }
}

/// Window › Space…: how much each folder takes and how much deleting it frees, one folder at a time.
final class SpaceWindowController: NSWindowController, NSWindowDelegate, NSTableViewDataSource, NSTableViewDelegate, NSMenuItemValidation {
    private var job: SpaceJob?
    private var root = "/"
    /// Real paths from the measured folder down to the one shown.
    private var trail: [String] = []
    private var level: [String: Any] = [:]
    private var items: [[String: Any]] = []
    private var timer: Timer?
    private let table = SpaceTable()
    private let backButton = NSButton()
    private let pathLabel = NSTextField(labelWithString: "")
    private let summary = NSTextField(labelWithString: "")
    private let status = NSTextField(labelWithString: "")
    private let note = NSTextField(wrappingLabelWithString: "")
    private let spinner = NSProgressIndicator()
    private lazy var cancelButton = NSButton(title: String(localized: "取消"), target: self, action: #selector(cancelWalk(_:)))
    private lazy var chooseButton = NSButton(title: String(localized: "选择文件夹…"), target: self, action: #selector(chooseFolder(_:)))
    private lazy var againButton = NSButton(title: String(localized: "重新计算"), target: self, action: #selector(recalculate(_:)))
    /// “已移到废纸篓 N 项 · ⌘Z 放回 · …” with Undo beside it (the shared UndoNotice): ⌘Z and Undo are one step, run once.
    /// It stays until this window measures again or closes; while it speaks it takes the progress line's place.
    private lazy var undoNotice = UndoNotice(undoManager: { [weak self] in self?.window?.undoManager })
    private lazy var undoBar = UndoNoticeBar(notice: undoNotice)
    private(set) var doneForTesting = false

    /// Moved to the Trash from this window. The core's tree still holds them, so each level shown leaves them out and
    /// every folder that held one shows that much less at once — and the folder the Trash is in, when this tree has it,
    /// that much more: what went to the Trash takes the same room until the Trash is emptied.
    private struct Moved { let path: String; let trash: String; let allocated: Int64; let freeable: Int64; let files: Int64 }
    private var moved: [Moved] = []
    /// Open, reveal and copy from the keys and the context menu (the shared FileRow). Self-test runs only note open and
    /// reveal, and copy to a private pasteboard: never another app, the Finder or the owner's clipboard.
    private lazy var fileEffects = FileRow.Effects(
        pasteboard: Self.pasteboard,
        open: { [weak self] urls in self?.open(urls) },
        reveal: { [weak self] urls in if self?.dry("reveal", urls) == false { FileRow.reveal(urls) } })
    static let pasteboard: NSPasteboard = Prefs.readOnly || Prefs.lifecycleSelfTest
        ? NSPasteboard(name: NSPasteboard.Name("cyou.tianli.sift.selftest.space.\(getpid())")) : .general
    /// What a verification run asked for instead of doing it (“open alpha.bin”, “trash child.bin”).
    private(set) var requestsForTesting: [String] = []
    private var fixtureForTesting: URL?

    private static let bytes: ByteCountFormatter = {
        let f = ByteCountFormatter()
        f.countStyle = .file
        return f
    }()

    init() {
        let window = SpaceWindow(contentRect: NSRect(x: 0, y: 0, width: 900, height: 580),
                                 styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: true)
        window.title = String(localized: "空间")
        window.minSize = NSSize(width: 640, height: 360)
        window.isReleasedWhenClosed = false
        super.init(window: window)
        window.delegate = self
        window.controller = self
        build()
    }

    required init?(coder: NSCoder) { fatalError() }

    private func build() {
        guard let content = window?.contentView else { return }
        backButton.image = NSImage(systemSymbolName: "chevron.left", accessibilityDescription: String(localized: "上一层"))
        backButton.bezelStyle = .rounded
        backButton.target = self
        backButton.action = #selector(goBack(_:))
        backButton.toolTip = String(localized: "上一层") + " (⌘[)"
        pathLabel.font = .systemFont(ofSize: 13, weight: .semibold)
        pathLabel.lineBreakMode = .byTruncatingMiddle
        pathLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        summary.textColor = .secondaryLabelColor
        summary.lineBreakMode = .byTruncatingTail
        summary.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        status.textColor = .secondaryLabelColor
        spinner.style = .spinning
        spinner.controlSize = .small
        note.textColor = .secondaryLabelColor
        note.font = .systemFont(ofSize: 11)
        note.stringValue = String(localized: "删了能腾：只算不和别的文件共用的部分（APFS 克隆共用磁盘块，删掉其中一份腾不出空间）；同一文件夹里互为克隆的两份都算共用，删整个文件夹可能腾得更多。硬链接只算一次。")

        let top = NSStackView(views: [backButton, pathLabel, NSView(), chooseButton, againButton])
        top.orientation = .horizontal
        top.spacing = 8
        let progress = NSStackView(views: [spinner, status, undoBar, cancelButton])
        progress.orientation = .horizontal
        progress.spacing = 8

        for (id, title, width, alignment) in [
            ("name", String(localized: "名称"), 330.0, NSTextAlignment.left),
            ("allocated", String(localized: "占用"), 100.0, .right),
            ("private", String(localized: "删了能腾"), 100.0, .right),
            ("files", String(localized: "文件数"), 90.0, .right),
            ("mtime", String(localized: "修改时间"), 150.0, .left),
        ] {
            let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier(id))
            column.title = title
            column.width = width
            column.headerCell.alignment = alignment
            column.sortDescriptorPrototype = NSSortDescriptor(key: id, ascending: id == "name")
            table.addTableColumn(column)
        }
        table.sortDescriptors = [NSSortDescriptor(key: "allocated", ascending: false)]
        table.rowHeight = 24
        table.usesAlternatingRowBackgroundColors = true
        table.columnAutoresizingStyle = .firstColumnOnlyAutoresizingStyle
        table.dataSource = self
        table.delegate = self
        table.target = self
        table.doubleAction = #selector(openSelection(_:))
        table.controller = self
        // Dragging a row out gives the item itself (FileRow.dragWriter), as the search list does.
        table.setDraggingSourceOperationMask(.copy, forLocal: false)
        // Right-click: what this row can do (FileRow.menu): the clicked row, or the selection when it is selected.
        table.menu = FileRow.menu(for: { [weak self] in self?.actionURLs() ?? [] },
                                  preview: { [weak self] in self?.previewFromMenu() },
                                  trash: { [weak self] urls in self?.trash(urls) },
                                  extra: { [weak self] urls in
                                      [FileRow.Action("info", String(localized: "Get Info", table: "Search"), key: "⌘I") { self?.showInfo(urls) }]
                                  },
                                  effects: fileEffects)
        undoBar.isHidden = true
        undoNotice.watch { [weak self] notice in
            self?.status.isHidden = !notice.text.isEmpty
            self?.undoBar.isHidden = notice.text.isEmpty
        }
        let scroll = NSScrollView()
        scroll.documentView = table
        scroll.hasVerticalScroller = true
        scroll.borderType = .noBorder

        let stack = NSStackView(views: [top, summary, progress, scroll, note])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 8
        stack.edgeInsets = NSEdgeInsets(top: 12, left: 14, bottom: 12, right: 14)
        stack.translatesAutoresizingMaskIntoConstraints = false
        content.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            stack.topAnchor.constraint(equalTo: content.topAnchor),
            stack.bottomAnchor.constraint(equalTo: content.bottomAnchor),
            top.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -28),
            summary.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -28),
            scroll.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -28),
            note.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -28),
        ])
        scroll.setContentHuggingPriority(.defaultLow, for: .vertical)
        window?.initialFirstResponder = table
    }

    /// Shows the window and measures `path` unless that walk is already there.
    func show(path: String? = nil) {
        if let path, path != root || job == nil { start(path) } else if job == nil { start(root) }
        showWindow(nil)
        window?.makeKeyAndOrderFront(nil)
    }

    func prepareOffscreen(size: NSSize) {
        guard let window else { return }
        window.setFrame(NSRect(origin: NSPoint(x: -20000, y: -20000), size: size), display: false)
        window.contentView?.layoutSubtreeIfNeeded()
    }

    func start(_ path: String) {
        timer?.invalidate()
        job = nil
        root = path
        trail = []
        level = [:]
        items = []
        moved = []
        undoNotice.clear()
        status.textColor = .secondaryLabelColor
        doneForTesting = false
        table.reloadData()
        pathLabel.stringValue = path
        summary.stringValue = ""
        job = SpaceJob(path: path)
        setRunning(true)
        tick()
        timer = Timer.scheduledTimer(withTimeInterval: 0.25, repeats: true) { [weak self] _ in self?.tick() }
    }

    private func setRunning(_ running: Bool) {
        spinner.isHidden = !running
        cancelButton.isHidden = !running
        if running { spinner.startAnimation(nil) } else { spinner.stopAnimation(nil) }
        againButton.isEnabled = !running
        backButton.isEnabled = !running && trail.count > 1
    }

    private func tick() {
        guard let job else { return }
        let state = job.poll()
        let count = { (key: String) in Format.count((state[key] as? NSNumber)?.uint64Value ?? 0) }
        guard state["done"] as? Bool == true else {
            status.stringValue = String(format: String(localized: "正在计算… %@ 个文件夹，%@ 个文件，已计 %@"),
                                        count("folders"), count("files"), size(state["allocated"]))
            return
        }
        timer?.invalidate()
        timer = nil
        doneForTesting = true
        setRunning(false)
        if let error = state["error"] as? [String: Any] {
            let code = error["code"] as? String
            status.stringValue = code == "cancelled" ? String(localized: "已取消")
                : String(format: String(localized: "计算失败：%@"), error["message"] as? String ?? "")
            status.isHidden = false
            return
        }
        let seconds = ((state["elapsed_ms"] as? NSNumber)?.doubleValue ?? 0) / 1000
        status.stringValue = String(format: String(localized: "算完了，用时 %@ 秒"), String(format: "%.1f", seconds))
        let real = state["real"] as? String ?? root
        trail = [real]
        show(level: real)
    }

    private func size(_ value: Any?) -> String {
        Self.bytes.string(fromByteCount: Int64(clamping: (value as? NSNumber)?.uint64Value ?? 0))
    }

    private func show(level path: String, select row: Int? = nil) {
        guard let job, var found = job.level(path) else { return }
        found = adjusted(found, at: found["path"] as? String ?? path)
        level = found
        items = (found["items"] as? [[String: Any]] ?? []).compactMap { item in
            guard let shown = item["path"] as? String else { return item }
            if moved.contains(where: { $0.path == shown }) { return nil }
            return adjusted(item, at: shown)
        }
        if let rest = found["rest"] as? [String: Any], ((rest["count"] as? NSNumber)?.intValue ?? 0) > 0 {
            var row = rest
            row["rest"] = true
            row["name"] = String(format: String(localized: "其余 %@ 项（各不到 1 MB，或排在后面）"), Format.count((rest["count"] as? NSNumber)?.uint64Value ?? 0))
            items.append(row)
        }
        sortItems()
        pathLabel.stringValue = found["path"] as? String ?? path
        var line = String(format: String(localized: "占用 %@ · 删了能腾 %@ · %@ 个文件"),
                          size(found["allocated"]), size(found["private"]), Format.count((found["files"] as? NSNumber)?.uint64Value ?? 0))
        if let volume = found["volume"] as? [String: Any] {
            line += " · " + String(format: String(localized: "宗卷 %@，可用 %@"), size(volume["total"]), size(volume["available"]))
        }
        summary.stringValue = line
        var notes: [String] = []
        let skipped = found["skipped"] as? [String: Any] ?? [:]
        let skippedCount = { (key: String) in (skipped[key] as? NSNumber)?.uint64Value ?? 0 }
        if skippedCount("needs_full_disk_access") > 0 {
            notes.append(String(format: String(localized: "%@ 个文件夹要完全磁盘访问才能算进来"), Format.count(skippedCount("needs_full_disk_access"))))
        }
        if skippedCount("unreadable") > 0 {
            notes.append(String(format: String(localized: "%@ 个文件夹没有权限读取，大小没算进去"), Format.count(skippedCount("unreadable"))))
        }
        if !notes.isEmpty { status.stringValue += " · " + notes.joined(separator: " · ") }
        backButton.isEnabled = trail.count > 1
        table.reloadData()
        if !items.isEmpty {
            let pick = min(max(row ?? 0, 0), items.count - 1)
            table.selectRowIndexes(IndexSet(integer: pick), byExtendingSelection: false)
            table.scrollRowToVisible(pick)
        }
    }

    private static func inside(_ path: String, _ folder: String) -> Bool {
        folder == "/" ? path.count > 1 && path.hasPrefix("/") : path.hasPrefix(folder + "/")
    }

    /// A folder's numbers with this window's moves to the Trash taken out (and put where the Trash is).
    private func adjusted(_ object: [String: Any], at folder: String) -> [String: Any] {
        var out = object
        for item in moved {
            let sign = (Self.inside(item.trash, folder) ? Int64(1) : 0) - (Self.inside(item.path, folder) ? 1 : 0)
            guard sign != 0 else { continue }
            for (key, amount) in [("allocated", item.allocated), ("private", item.freeable), ("files", item.files)] {
                out[key] = NSNumber(value: max(0, ((out[key] as? NSNumber)?.int64Value ?? 0) + sign * amount))
            }
        }
        return out
    }

    private func sortItems() {
        guard let descriptor = table.sortDescriptors.first, let key = descriptor.key else { return }
        let rest = items.filter { $0["rest"] as? Bool == true }
        var rows = items.filter { $0["rest"] as? Bool != true }
        rows.sort { a, b in
            if key == "name" {
                let order = (a["name"] as? String ?? "").localizedStandardCompare(b["name"] as? String ?? "")
                return descriptor.ascending ? order == .orderedAscending : order == .orderedDescending
            }
            let x = (a[key] as? NSNumber)?.int64Value ?? 0, y = (b[key] as? NSNumber)?.int64Value ?? 0
            return descriptor.ascending ? x < y : x > y
        }
        items = rows + rest
    }

    private func realPath(_ item: [String: Any]) -> String? {
        item["real_path"] as? String ?? item["path"] as? String
    }

    // MARK: Actions

    private var selectedItem: [String: Any]? {
        let row = table.selectedRow
        guard items.indices.contains(row), items[row]["rest"] as? Bool != true else { return nil }
        return items[row]
    }

    private var selectedURL: URL? { url(of: table.selectedRow) }
    private var selectedURLs: [URL] { selectedURL.map { [$0] } ?? [] }

    private func url(of row: Int) -> URL? {
        guard items.indices.contains(row), items[row]["rest"] as? Bool != true, let path = items[row]["path"] as? String else { return nil }
        return URL(fileURLWithPath: path, isDirectory: items[row]["kind"] as? String == "folder")
    }

    /// Like the Finder: a right-clicked row that is not selected is the one the menu acts on; otherwise the selection.
    private func actionURLs() -> [URL] {
        let clicked = table.clickedRow
        if clicked >= 0, clicked != table.selectedRow { return url(of: clicked).map { [$0] } ?? [] }
        return selectedURLs
    }

    /// In verification runs, note the request instead of doing it (Prefs.dryRun).
    private func dry(_ action: String, _ urls: [URL]) -> Bool {
        guard Prefs.dryRun(action, urls.map(\.path)) else { return false }
        requestsForTesting.append(([action] + urls.map(\.lastPathComponent)).joined(separator: " "))
        return true
    }

    /// ↩, double-click, ⌘↓, ⌘O and the context menu's Open: a file opens in its default app, a folder goes one level in.
    @objc func openSelection(_ sender: Any?) { open(actionURLs()) }

    private func open(_ urls: [URL]) {
        guard let url = urls.first, let row = items.firstIndex(where: { $0["path"] as? String == url.path }) else { return }
        let item = items[row]
        if item["kind"] as? String == "file" {
            if !dry("open", urls) { FileRow.open(urls) }
            return
        }
        guard item["unreadable"] as? Bool != true, let path = realPath(item),
              job?.level(path) != nil else { NSSound.beep(); return }
        trail.append(path)
        show(level: path)
    }

    @objc func goBack(_ sender: Any?) {
        guard trail.count > 1 else { NSSound.beep(); return }
        let left = trail.removeLast()
        show(level: trail[trail.count - 1])
        if let row = items.firstIndex(where: { realPath($0) == left }) {
            table.selectRowIndexes(IndexSet(integer: row), byExtendingSelection: false)
            table.scrollRowToVisible(row)
        }
    }

    @objc func revealSelection(_ sender: Any?) {
        let urls = actionURLs()
        if !urls.isEmpty { fileEffects.reveal(urls) }
    }

    /// Edit › Copy (⌘C): the item itself, with its path as text (FileRow.copy).
    @objc func copy(_ sender: Any?) {
        let urls = actionURLs()
        if !urls.isEmpty { fileEffects.copyFiles(urls) }
    }

    /// Edit › Copy Path (and ⌥⌘C through FileRow.handleKey).
    @objc func copyPaths(_ sender: Any?) {
        let urls = actionURLs()
        if !urls.isEmpty { fileEffects.copyPathText(urls) }
    }

    @objc func copyNames(_ sender: Any?) {
        let urls = actionURLs()
        guard !urls.isEmpty else { return }
        Self.pasteboard.clearContents()
        Self.pasteboard.setString(urls.map(\.lastPathComponent).joined(separator: "\n"), forType: .string)
    }

    /// ⌃⇧⌘S / File › Share…, as in the search window: the system share picker beside the row.
    @objc func shareSelection(_ sender: Any?) {
        let files = actionURLs().map { $0.resolvingSymlinksInPath() }
        guard !files.isEmpty, !dry("share", files) else { return }
        let clicked = table.clickedRow
        SearchWindowController.presentSharePicker(files, row: clicked >= 0 ? clicked : table.selectedRow, in: table)
    }

    /// ⌘I / File › Get Info, as in the search window.
    @objc func showFileInfo(_ sender: Any?) { showInfo(actionURLs()) }

    private func showInfo(_ urls: [URL]) {
        guard let url = urls.first, !dry("file info", [url]), let window else { return }
        SearchWindowController.presentInfo(path: url.path, in: window)
    }

    /// ⌘⌫ / File › Move to Trash / the context menu: moved at once, no dialog (owner-standard rule 6). The numbers here
    /// go down at once; ⌘Z or Undo puts it back.
    @objc func moveToTrash(_ sender: Any?) { trash(actionURLs()) }

    private func trash(_ urls: [URL]) {
        guard !urls.isEmpty, !dry("trash", urls) else { return }
        moveToTrash(urls: urls)
    }

    /// The move itself (the lifecycle self-test calls it on its own mounted volume).
    @discardableResult
    func moveToTrash(urls: [URL]) -> WindowTrash {
        let shown = urls.compactMap { url in items.first { $0["path"] as? String == url.path } }
        let row = table.selectedRow
        let batch = WindowTrash.move(urls)
        var freeable: Int64 = 0
        for item in batch.items {
            guard let numbers = shown.first(where: { $0["path"] as? String == item.original.path }) else { continue }
            let number = { (key: String) in (numbers[key] as? NSNumber)?.int64Value ?? 0 }
            moved.append(Moved(path: item.original.path, trash: item.trashed.path, allocated: number("allocated"),
                               freeable: number("private"), files: number("files")))
            freeable += number("private")
        }
        if let current = trail.last { show(level: current, select: row) }
        var text = batch.summary
        if !batch.items.isEmpty {
            // Moving to the Trash frees nothing yet (same volume); emptying it does.
            text += " · " + String(format: String(localized: "倒掉废纸篓后才腾出 %@"), size(NSNumber(value: freeable)))
        }
        batch.offer(on: undoNotice, text: text, lasts: nil) { [weak self] result in self?.didPutBack(result) }
        return batch
    }

    private func didPutBack(_ result: FileActions.PutBackResult) {
        let restored = Set(result.restored.map(\.original.path))
        moved.removeAll { restored.contains($0.path) }
        if let current = trail.last, job != nil {
            show(level: current)
            if let row = items.firstIndex(where: { ($0["path"] as? String).map(restored.contains) == true }) {
                table.selectRowIndexes(IndexSet(integer: row), byExtendingSelection: false)
                table.scrollRowToVisible(row)
            }
        }
        var parts = [String(localized: "Put back: \(Format.count(result.restored.count))", table: "Search")]
        parts += result.failed.map { "\($0.item.original.path) — \(SiftText.title($0.reason))" }
        undoNotice.say(parts.joined(separator: " · "), problem: !result.failed.isEmpty)
    }

    var undoButtonShownForTesting: Bool { undoNotice.canUndo && !undoBar.button.isHidden }
    /// Clicks the status line's Undo as a person does (its own target and action); false when it is not shown.
    @discardableResult
    func pressUndoForTesting() -> Bool {
        guard undoButtonShownForTesting else { return false }
        return undoBar.button.sendAction(undoBar.button.action, to: undoBar.button.target)
    }
    var selectedURLForTesting: URL? { selectedURL }
    /// The line shown: the notice while it speaks, else the progress line.
    var statusForTesting: String { undoNotice.text.isEmpty ? status.stringValue : undoNotice.text }
    var summaryForTesting: String { summary.stringValue }
    /// This level's numbers as shown (after moves to the Trash), and its rows' names.
    var levelAllocatedForTesting: Int64 { (level["allocated"] as? NSNumber)?.int64Value ?? -1 }
    var allRowNamesForTesting: [String] { items.map { $0["name"] as? String ?? "" } }
    func select(nameForTesting name: String) -> Bool {
        guard let row = items.firstIndex(where: { $0["name"] as? String == name }) else { return false }
        table.selectRowIndexes(IndexSet(integer: row), byExtendingSelection: false)
        return true
    }

    private var previewItems: [QuickPreview.Item] {
        selectedURL.map { [QuickPreview.Item($0)] } ?? []
    }

    /// The context menu's Quick Look on a row that is not selected: select it first, so the panel then follows ↑ ↓.
    private func previewFromMenu() {
        let clicked = table.clickedRow
        if clicked >= 0, clicked != table.selectedRow, url(of: clicked) != nil {
            table.selectRowIndexes(IndexSet(integer: clicked), byExtendingSelection: false)
        }
        toggleQuickLook(nil)
    }

    @objc func toggleQuickLook(_ sender: Any?) {
        guard let url = selectedURL, !dry("quick look", [url]) else { return }
        QuickPreview.shared.toggle(in: window, items: { [weak self] in self?.previewItems ?? [] },
                                   onKey: { [weak self] event in self?.previewKey(event) ?? false })
    }

    private func previewKey(_ event: NSEvent) -> Bool {
        guard SpaceTable.modifiers(event).isEmpty, event.keyCode == 125 || event.keyCode == 126 else { return false }
        let row = table.selectedRow + (event.keyCode == 125 ? 1 : -1)
        if items.indices.contains(row), items[row]["rest"] as? Bool != true {
            table.selectRowIndexes(IndexSet(integer: row), byExtendingSelection: false)
            table.scrollRowToVisible(row)
        }
        return true
    }

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        guard let window, window === NSApp.keyWindow else { return false }
        switch item.action {
        // Main-menu file commands act on files only while the list has focus, as in the search window: with the note's
        // text selected the field editor is first responder and ⌘⌫, ⌘I, ⌘O, ⌘R… must not reach the selected row.
        // (The right-click menu is FileRow.menu: its items target their own filler and never come through here.)
        case #selector(openSelection(_:)):
            return window.firstResponder === table && selectedURL != nil && selectedItem?["unreadable"] as? Bool != true
        case #selector(revealSelection(_:)), #selector(toggleQuickLook(_:)), #selector(copy(_:)),
             #selector(copyPaths(_:)), #selector(copyNames(_:)), #selector(moveToTrash(_:)), #selector(showFileInfo(_:)),
             #selector(shareSelection(_:)):
            return window.firstResponder === table && selectedURL != nil
        default: return true
        }
    }

    @objc func cancelWalk(_ sender: Any?) { job?.cancel() }

    @objc func recalculate(_ sender: Any?) { start(root) }

    @objc func chooseFolder(_ sender: Any?) {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.directoryURL = URL(fileURLWithPath: trail.last ?? NSHomeDirectory())
        guard let window else { return }
        panel.beginSheetModal(for: window) { [weak self] response in
            if response == .OK, let url = panel.url { self?.start(url.path) }
        }
    }

    func windowWillClose(_ notification: Notification) {
        if window?.nextResponder === QuickPreview.shared { QuickPreview.shared.close() }
        // The walk and its tree are only for this window. (A move to the Trash can still be put back with ⌘Z.)
        timer?.invalidate()
        timer = nil
        job = nil
        items = []
        level = [:]
        moved = []
        undoNotice.clear()
        table.reloadData()
    }

    // MARK: Table

    func numberOfRows(in tableView: NSTableView) -> Int { items.count }

    func tableView(_ tableView: NSTableView, pasteboardWriterForRow row: Int) -> NSPasteboardWriting? {
        url(of: row).map(FileRow.dragWriter)
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        if window?.nextResponder === QuickPreview.shared { QuickPreview.shared.refresh() }
    }

    func tableView(_ tableView: NSTableView, sortDescriptorsDidChange oldDescriptors: [NSSortDescriptor]) {
        sortItems()
        tableView.reloadData()
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard let id = tableColumn?.identifier, row < items.count else { return nil }
        let cell = (tableView.makeView(withIdentifier: id, owner: nil) as? NSTableCellView) ?? makeCell(id)
        let item = items[row]
        let rest = item["rest"] as? Bool == true
        switch id.rawValue {
        case "name":
            let folder = item["kind"] as? String == "folder"
            if rest {
                cell.imageView?.image = nil
            } else if let path = realPath(item) {
                let file = ResultRow(path: path, size: 0, mtime: 0, ctime: 0, kind: folder ? 1 : 0, known: true)
                cell.imageView?.image = IconCache.shared.icon(for: file)
            }
            var name = item["name"] as? String ?? ""
            if item["unreadable"] as? Bool == true { name += "  " + String(localized: "（没有权限读取）") }
            cell.textField?.stringValue = name
            cell.textField?.textColor = rest ? .secondaryLabelColor : .labelColor
        case "allocated", "private":
            cell.textField?.stringValue = size(item[id.rawValue])
        case "files":
            cell.textField?.stringValue = Format.count((item["files"] as? NSNumber)?.uint64Value ?? 0)
        default:
            let seconds = (item["mtime"] as? NSNumber)?.int64Value ?? 0
            cell.textField?.stringValue = rest || seconds <= 0 ? "" : Format.date(UInt32(clamping: seconds))
        }
        return cell
    }

    private func makeCell(_ id: NSUserInterfaceItemIdentifier) -> NSTableCellView {
        let cell = NSTableCellView()
        cell.identifier = id
        let text = NSTextField(labelWithString: "")
        text.translatesAutoresizingMaskIntoConstraints = false
        text.usesSingleLineMode = true
        text.lineBreakMode = .byTruncatingTail
        let numeric = ["allocated", "private", "files"].contains(id.rawValue)
        text.font = numeric ? .monospacedDigitSystemFont(ofSize: 13, weight: .regular) : .systemFont(ofSize: 13)
        if id.rawValue != "name" { text.textColor = .secondaryLabelColor }
        if numeric { text.alignment = .right }
        cell.addSubview(text)
        cell.textField = text
        var leading = text.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 2)
        if id.rawValue == "name" {
            let image = NSImageView()
            image.translatesAutoresizingMaskIntoConstraints = false
            cell.addSubview(image)
            cell.imageView = image
            NSLayoutConstraint.activate([
                image.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 2),
                image.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
                image.widthAnchor.constraint(equalToConstant: 16),
                image.heightAnchor.constraint(equalToConstant: 16),
            ])
            leading = text.leadingAnchor.constraint(equalTo: image.trailingAnchor, constant: 6)
        }
        NSLayoutConstraint.activate([
            leading,
            text.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -4),
            text.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
        ])
        return cell
    }

    // MARK: Offscreen check (`Sift --snapshot out.png --space <folder>`)

    var rowNamesForTesting: [String] { items.prefix(8).map { $0["name"] as? String ?? "" } }

    /// A real retained tree from a disposable scan. System actions in UI self-test go through Prefs.dryRun.
    func prepareGestureFixtureForTesting() async -> Bool {
        guard Prefs.readOnly else { return false }
        let fm = FileManager.default
        let base = fm.temporaryDirectory.appendingPathComponent("sift-space-\(UUID().uuidString)", isDirectory: true)
        fixtureForTesting = base   // removed when gestureChecksForTesting is done (copy writes real file URLs)
        do {
            try fm.createDirectory(at: base.appendingPathComponent("folder"), withIntermediateDirectories: true)
            let data = Data(repeating: 0x61, count: 1_200_000)
            for name in ["alpha.bin", "beta.bin", "folder/child.bin"] {
                try data.write(to: base.appendingPathComponent(name))
            }
            try Data([1]).write(to: base.appendingPathComponent("tiny.txt"))
        } catch { return false }
        table.sortDescriptors = [NSSortDescriptor(key: "name", ascending: true)]
        start(base.path)
        let deadline = ProcessInfo.processInfo.systemUptime + 3
        while !doneForTesting, ProcessInfo.processInfo.systemUptime < deadline {
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        _ = window?.makeFirstResponder(table)
        return doneForTesting && selectedURL?.lastPathComponent == "alpha.bin"
    }

    /// Feeds each key and gesture of the list to the same function the window uses (`performTableKey`, `windowKey`,
    /// the context menu, the drag source). Read-only run: open, reveal, Quick Look, Get Info and trash are only noted
    /// (`requestsForTesting`), copy goes to the private pasteboard. The real move to the Trash and ⌘Z are in the
    /// lifecycle self-test, on its own mounted volume.
    func gestureChecksForTesting() -> [String: Bool] {
        defer { if let base = fixtureForTesting { try? FileManager.default.removeItem(at: base); fixtureForTesting = nil } }
        guard Prefs.readOnly, selectedURL?.lastPathComponent == "alpha.bin" else { return ["space.fixture": false] }
        func key(_ code: UInt16, _ modifiers: NSEvent.ModifierFlags = [], _ characters: String = "") -> NSEvent {
            NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: 0,
                             windowNumber: 0, context: nil, characters: characters,
                             charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code)!
        }
        func select(_ name: String) { _ = self.select(nameForTesting: name) }
        func row(_ name: String) -> Int { items.firstIndex { $0["name"] as? String == name } ?? -1 }
        /// `run` handled it and asked for exactly `request` (nothing else).
        func asked(_ request: String, _ run: () -> Bool) -> Bool {
            let before = requestsForTesting.count
            return run() && requestsForTesting.count == before + 1 && requestsForTesting.last == request
        }
        let board = Self.pasteboard
        func files() -> [String] {
            ((board.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]) ?? []).map(\.path)
        }
        let alpha = selectedURL?.path ?? ""
        var checks: [String: Bool] = [:]
        let open = #selector(openSelection(_:))
        checks["space.pasteboardIsPrivate"] = board.name != NSPasteboard.general.name
        checks["space.doubleClickOpensFile"] = table.doubleAction == open && table.target === self
            && asked("open alpha.bin") { openSelection(table); return true }
        checks["space.returnOpensFile"] = asked("open alpha.bin") { performTableKey(key(36, [], "\r")) }
        checks["space.keypadEnterOpensFile"] = asked("open alpha.bin") { performTableKey(key(76, [.numericPad], "\u{3}")) }
        checks["space.commandDownOpensFile"] = asked("open alpha.bin") { performTableKey(key(125, [.command, .numericPad, .function])) }
        checks["space.spacePreviewsSelectedFile"] = asked("quick look alpha.bin") { performTableKey(key(49, [], " ")) }
            && previewItems.first?.url.lastPathComponent == "alpha.bin"
        checks["space.previewDownFollowsFile"] = previewKey(key(125, [.numericPad, .function]))
            && previewItems.first?.url.lastPathComponent == "beta.bin"
        checks["space.previewUpFollowsFile"] = previewKey(key(126, [.numericPad, .function]))
            && previewItems.first?.url.lastPathComponent == "alpha.bin"
        checks["space.previewClosesWithSystemKeys"] = !previewKey(key(49)) && !previewKey(key(53))

        board.clearContents()
        checks["space.commandCCopiesTheFile"] = performTableKey(key(8, .command, "c")) && files() == [alpha]
            && board.string(forType: .string) == alpha
        board.clearContents()
        checks["space.optionCommandCCopiesThePath"] = performTableKey(key(8, [.command, .option], "c")) && files().isEmpty
            && board.string(forType: .string) == alpha
        board.clearContents()
        copyPaths(nil)
        checks["space.menuCopyPathCopiesThePath"] = files().isEmpty && board.string(forType: .string) == alpha
        checks["space.commandRReveals"] = asked("reveal alpha.bin") { performTableKey(key(15, .command, "r")) }
        checks["space.commandDeleteTrashesInPlace"] = asked("trash alpha.bin") { performTableKey(key(51, .command, "\u{7f}")) }
            && selectedURL?.path == alpha && trail.count == 1
        checks["space.getInfoActsOnTheRow"] = asked("file info alpha.bin") { showFileInfo(nil); return true }

        select("folder")
        let enter = key(125, [.command, .numericPad, .function])
        checks["space.commandDownEntersFolder"] = performTableKey(enter) && selectedURL?.lastPathComponent == "child.bin"
        let quiet = requestsForTesting.count
        checks["space.plainDeleteDoesNothing"] = !performTableKey(key(51, [], "\u{7f}"))
            && selectedURL?.lastPathComponent == "child.bin" && trail.count == 2 && requestsForTesting.count == quiet
        checks["space.commandUpReturns"] = performTableKey(key(126, [.command, .numericPad, .function]))
            && selectedURL?.lastPathComponent == "folder"
        checks["space.returnEntersFolder"] = performTableKey(key(36, [], "\r")) && selectedURL?.lastPathComponent == "child.bin"
        checks["space.commandBracketReturns"] = performTableKey(key(33, .command, "["))
            && selectedURL?.lastPathComponent == "folder"

        // ⌘-keys go to the list only while it has focus; selected text keeps ⌘C (copy:) for itself.
        select("alpha.bin")
        _ = window?.makeFirstResponder(table)
        board.clearContents()
        checks["space.windowGivesCommandKeysToTheList"] = windowKey(key(8, .command, "c")) && files() == [alpha]
        // Select the note's text as a drag over it does: the window's field editor becomes first responder.
        // (makeFirstResponder(note) is refused by a label and leaves the window itself first responder.)
        note.selectText(nil)
        board.clearContents()
        let untouched = requestsForTesting.count
        checks["space.selectedTextKeepsCommandC"] = window?.firstResponder !== table && !windowKey(key(8, .command, "c"))
            && !windowKey(key(51, .command, "\u{7f}")) && files().isEmpty && requestsForTesting.count == untouched
        // …and the main menu's file commands are grey: ⌘⌫ (File › Move to Trash), ⌘I, ⌘O, ⌘R would reach this window
        // through the responder chain, but must not act on the selected row while the note's text has focus.
        let menuItems = NSApp.mainMenu?.items.compactMap(\.submenu).flatMap(\.items) ?? []
        let fileCommands = [#selector(moveToTrash(_:)), #selector(showFileInfo(_:)), #selector(openSelection(_:)),
                            #selector(revealSelection(_:)), #selector(copyPaths(_:))]
        func mainMenuFileCommands(enabled: Bool) -> Bool {
            NSApp.mainMenu?.items.compactMap(\.submenu).forEach { $0.update() }
            return fileCommands.allSatisfy { selector in
                let matching = menuItems.filter { $0.action == selector && $0.target == nil }
                return !matching.isEmpty && matching.allSatisfy { item in
                    let target = NSApp.target(forAction: selector, to: nil, from: item) as AnyObject?
                    return item.isEnabled == enabled && target === self && validateMenuItem(item) == enabled
                }
            }
        }
        checks["space.selectedTextGraysMainMenuFileCommands"] = window?.firstResponder is NSText
            && mainMenuFileCommands(enabled: false) && requestsForTesting.count == untouched
        _ = window?.makeFirstResponder(table)
        checks["space.listFocusEnablesMainMenuFileCommands"] = mainMenuFileCommands(enabled: true)

        // Right-click: the shared file-row menu, plus Get Info.
        var ids: [String] = []
        if let menu = table.menu {
            menu.delegate?.menuNeedsUpdate?(menu)
            ids = menu.items.map { $0.isSeparatorItem ? "-" : $0.identifier?.rawValue ?? $0.title }
            func run(_ id: String) -> Bool {
                guard let item = menu.items.first(where: { $0.identifier?.rawValue == id }), let action = item.action else { return false }
                return NSApp.sendAction(action, to: item.target, from: item)
            }
            checks["space.menuTrashActsOnTheRow"] = asked("trash alpha.bin") { run("fileRow.trash") }
            checks["space.menuGetInfoActsOnTheRow"] = asked("file info alpha.bin") { run("fileRow.info") }
            checks["space.menuOpenActsOnTheRow"] = asked("open alpha.bin") { run("fileRow.open") }
            checks["space.menuQuickLookActsOnTheRow"] = asked("quick look alpha.bin") { run("fileRow.quickLook") }
        }
        checks["space.contextMenuIsTheFileRow"] = ids == ["fileRow.open", "fileRow.quickLook", "fileRow.reveal", "-", "fileRow.copy",
                                                          "fileRow.copyPath", "-", "fileRow.trash", "-", "fileRow.info"]
        checks["space.dragOutIsTheFile"] = (tableView(table, pasteboardWriterForRow: row("alpha.bin")) as? NSURL)?.path == alpha

        if let rest = items.firstIndex(where: { $0["rest"] as? Bool == true }) {
            table.selectRowIndexes(IndexSet(integer: rest), byExtendingSelection: false)
            var emptyMenu = false
            if let menu = table.menu { menu.delegate?.menuNeedsUpdate?(menu); emptyMenu = menu.items.isEmpty }
            let before = requestsForTesting.count
            checks["space.aggregateRowHasNoFileActions"] = !performTableKey(key(49, [], " ")) && previewItems.isEmpty
                && !performTableKey(key(51, .command, "\u{7f}")) && !performTableKey(key(36, [], "\r"))
                && emptyMenu && tableView(table, pasteboardWriterForRow: rest) == nil && requestsForTesting.count == before
        } else { checks["space.aggregateRowHasNoFileActions"] = false }
        select("alpha.bin")
        return checks
    }

    /// The lifecycle self-test: measure `path` (its own mounted volume) and wait for the walk.
    func measureForTesting(_ path: String) async -> Bool {
        start(path)
        let deadline = ProcessInfo.processInfo.systemUptime + 10
        while !doneForTesting, ProcessInfo.processInfo.systemUptime < deadline {
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        return doneForTesting && !items.isEmpty
    }

    func writeSnapshot(to url: URL) throws {
        guard let view = window?.contentView else { return }
        view.layoutSubtreeIfNeeded()
        for row in table.selectedRowIndexes { table.rowView(atRow: row, makeIfNecessary: false)?.isEmphasized = true }
        view.displayIfNeeded()
        guard let rep = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { return }
        view.cacheDisplay(in: view.bounds, to: rep)
        let image = NSImage(size: view.bounds.size)
        image.addRepresentation(rep)
        guard let out = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: rep.pixelsWide, pixelsHigh: rep.pixelsHigh,
                                         bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                                         colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0) else { return }
        out.size = view.bounds.size
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: out)
        view.effectiveAppearance.performAsCurrentDrawingAppearance {
            NSColor.windowBackgroundColor.setFill()
            view.bounds.fill()
        }
        image.draw(in: view.bounds)
        NSGraphicsContext.restoreGraphicsState()
        try out.representation(using: .png, properties: [:])?.write(to: url, options: .atomic)
    }
}

/// File and Edit commands use the main menu's responder chain. ⌘-keys reach the list's one key function first, but
/// only while the list has focus: selected text (the note under the table) keeps ⌘C and the rest of its keys.
final class SpaceWindow: NSWindow {
    weak var controller: SpaceWindowController?

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        if controller?.windowKey(event) == true { return true }
        return super.performKeyEquivalent(with: event)
    }
}

final class SpaceTable: NSTableView {
    weak var controller: SpaceWindowController?

    static func modifiers(_ event: NSEvent) -> NSEvent.ModifierFlags {
        event.modifierFlags.intersection([.command, .control, .option, .shift])
    }

    override func keyDown(with event: NSEvent) {
        if controller?.performTableKey(event) == true { return }
        super.keyDown(with: event)
    }
}

extension SpaceWindowController {
    /// SpaceWindow.performKeyEquivalent: a ⌘-key while the list has focus.
    fileprivate func windowKey(_ event: NSEvent) -> Bool {
        guard SpaceTable.modifiers(event).contains(.command), window?.firstResponder === table else { return false }
        return performTableKey(event)
    }

    /// Every key of the list goes through here (SpaceTable.keyDown, SpaceWindow's key equivalents, the self-test).
    /// Space's own keys first: ⌘↑ / ⌘[ up a level, ⌘↓ in (a file opens). Then the shared Finder-style file row
    /// (FileRow.handleKey): ↩ open (a folder goes in), Space Quick Look, ⌘C copy the item, ⌥⌘C copy its path,
    /// ⌘R Show in Finder, ⌘⌫ move to the Trash. A bare ⌫ is none of them and does nothing, as in the Finder.
    /// ⌘I (Get Info) and ⌘O are menu keys and reach `showFileInfo:` / `openSelection:` through the responder chain.
    fileprivate func performTableKey(_ event: NSEvent) -> Bool {
        if let action = navigation(for: event) {
            _ = perform(action, with: table)
            return true
        }
        return FileRow.handleKey(event, urls: selectedURLs, preview: { [weak self] in self?.toggleQuickLook(nil) },
                                 trash: { [weak self] urls in self?.trash(urls) }, effects: fileEffects)
    }

    private func navigation(for event: NSEvent) -> Selector? {
        guard SpaceTable.modifiers(event) == .command else { return nil }
        if event.keyCode == 126 || event.charactersIgnoringModifiers == "[" { return #selector(goBack(_:)) }
        if event.keyCode == 125 { return #selector(openSelection(_:)) }
        return nil
    }
}
