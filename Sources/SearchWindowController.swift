import AppKit

/// Result list keys, laid out like Cardinal's: Space previews, ↑ on the first
/// row returns to the search field, Esc hides. ↩ opens and ⌘↩ reveals (Sift extras).
final class ResultsTableView: NSTableView {
    var onSpace: (() -> Void)?
    var onTab: (() -> Void)?
    var onLeaveTop: (() -> Void)?
    var onEscape: (() -> Void)?
    var onReveal: (() -> Void)?
    var onTrash: (() -> Void)?

    override func keyDown(with event: NSEvent) {
        let mods = event.modifierFlags.intersection([.command, .option, .control, .shift])
        let plain = mods.isEmpty
        let isReturn = event.keyCode == 36 || event.keyCode == 76
        if plain && event.charactersIgnoringModifiers == " " {
            onSpace?()
        } else if plain && event.keyCode == 48 { // Tab
            onTab?()
        } else if plain && isReturn {
            _ = target?.perform(doubleAction, with: self)
        } else if mods == .command && isReturn {
            onReveal?()
        } else if mods == .command && event.keyCode == 51 { // ⌘⌫, list only
            onTrash?()
        } else if plain && event.keyCode == 126 && selectedRow == 0 && numberOfSelectedRows == 1 { // ↑ on row 0
            onLeaveTop?()
        } else if plain && event.keyCode == 53 { // Esc
            onEscape?()
        } else {
            super.keyDown(with: event)
        }
    }
}

final class SearchWindowController: NSWindowController, NSWindowDelegate, NSSearchFieldDelegate,
    NSTableViewDataSource, NSTableViewDelegate, NSMenuDelegate, NSMenuItemValidation
{
    private let engine: Engine
    private let model: ResultModel
    private let history = SearchHistory()

    private let searchField = NSSearchField()
    private let caseButton = NSButton()
    private let historyButton = NSButton()
    private let table = ResultsTableView()
    private let scroll = NSScrollView()
    private let statusLabel = NSTextField(labelWithString: "")
    private let countLabel = NSTextField(labelWithString: "")
    private let accessButton = NSButton()
    /// “已移到废纸篓 N 项 · ⌘Z 放回” with Undo beside it (the shared UndoNotice): ⌘Z and Undo are one step, run once.
    /// While it speaks it takes the status line's place; then the index status comes back.
    private lazy var undoNotice = UndoNotice(undoManager: { [weak self] in self?.window?.undoManager })
    private lazy var undoBar = UndoNoticeBar(notice: undoNotice)
    /// What a verification run asked the context menu for instead of doing it (“open a.txt”, Prefs.dryRun).
    private(set) var requestsForTesting: [String] = []
    private let typeFilter = NSPopUpButton()
    private let dateFilter = NSPopUpButton()
    private let sizeFilter = NSPopUpButton()
    private var lastIndexRevision: UInt64?
    private var lastBackgroundRefresh = -Double.infinity
    private var backgroundSearch = false
    private(set) var resultReloadsForTesting = 0
    private(set) var backgroundSearchesForTesting = 0
    private var selectionPaths = Set<String>()
    private var restoration: IndexSet?
    private var restoreAll = false

    private var generation = 0
    private var appliedGeneration = 0
    private var lastQueryMillis: Double = 0
    private var sortKey: SortKey? = UserDefaults.standard.object(forKey:"sortKey").flatMap { ($0 as? Int).flatMap { SortKey(rawValue:UInt8(clamping:$0)) } }
    private var sortDescending = UserDefaults.standard.bool(forKey:"sortDescending")
    private var caseInsensitive = UserDefaults.standard.object(forKey: "caseInsensitive") as? Bool ?? true
    private var statusTimer: Timer?
    private var lastError: String?
    private var engineState: EngineState = .starting
    /// ↑/↓ in the search field walk recent searches (index into `history.items`).
    private var historyCursor: Int?
    private var historyDraft = ""

    init(engine: Engine) {
        self.engine = engine
        model = ResultModel(engine: engine)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 920, height: 560),
            styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
            backing: .buffered, defer: true)
        window.title = "Sift"
        window.titlebarAppearsTransparent = true
        window.minSize = NSSize(width: 520, height: 280)
        if !Prefs.readOnly, !Prefs.headless { window.setFrameAutosaveName("SiftMain") }
        window.isReleasedWhenClosed = false
        window.tabbingMode = .disallowed
        super.init(window: window)
        window.delegate = self
        buildLayout()
        model.onRowsLoaded = { [weak self] range in self?.rowsArrived(range) }
        model.onResultsInvalidated = { [weak self] in self?.refreshResultsIfNeeded() }
        if window.frame.origin == .zero { window.center() }
    }

    required init?(coder: NSCoder) { fatalError() }

    // MARK: Layout

    private func buildLayout() {
        guard let content = window?.contentView else { return }

        searchField.placeholderString = SiftText.title("Search file names")
        searchField.delegate = self
        searchField.font = .systemFont(ofSize: 16)
        searchField.controlSize = .large
        searchField.sendsWholeSearchString = false
        searchField.sendsSearchStringImmediately = true
        (searchField.cell as? NSSearchFieldCell)?.searchMenuTemplate = nil
        searchField.setAccessibilityLabel(SiftText.title("Search file names"))


        caseButton.setButtonType(.pushOnPushOff)
        caseButton.bezelStyle = .texturedRounded
        caseButton.title = "Aa"
        caseButton.toolTip = String(localized: "Match Case", table: "Settings")
        caseButton.state = caseInsensitive ? .off : .on
        caseButton.target = self
        caseButton.action = #selector(toggleCaseFromButton)

        historyButton.bezelStyle = .texturedRounded
        historyButton.image = NSImage(systemSymbolName: "clock.arrow.circlepath", accessibilityDescription: String(localized: "Recent searches", table: "Search"))
        historyButton.toolTip = String(localized: "Recent searches (⌘Y)", table: "Search")
        historyButton.target = self
        historyButton.action = #selector(showHistory(_:))

        let input = NSStackView(views: [searchField, caseButton, historyButton]);input.spacing = 8
        typeFilter.addItems(withTitles:[String(localized: "All types", table: "Search"),"PDF","Word","Excel","HTML",String(localized: "PNG images", table: "Search"),"Markdown"])
        dateFilter.addItems(withTitles:[String(localized: "Any modification date", table: "Search"),String(localized: "Today", table: "Search"),String(localized: "This week", table: "Search")])
        sizeFilter.addItems(withTitles:[String(localized: "Any size", table: "Search"),String(localized: "Larger than 1 MB", table: "Search"),String(localized: "Larger than 100 MB", table: "Search")])
        for filter in [typeFilter,dateFilter,sizeFilter] { filter.controlSize = .small;filter.target = self;filter.action = #selector(filtersChanged) }
        let filters = NSStackView(views:[typeFilter,dateFilter,sizeFilter,NSView()]);filters.spacing = 6
        let top = NSStackView(views:[input,filters])
        top.orientation = .vertical;top.alignment = .leading;top.spacing = 6
        input.widthAnchor.constraint(equalTo:top.widthAnchor).isActive = true
        filters.widthAnchor.constraint(equalTo:top.widthAnchor).isActive = true
        top.translatesAutoresizingMaskIntoConstraints = false
        searchField.setContentHuggingPriority(.defaultLow, for: .horizontal)

        configureTable()
        scroll.documentView = table
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder
        scroll.translatesAutoresizingMaskIntoConstraints = false

        statusLabel.textColor = .secondaryLabelColor
        statusLabel.font = .systemFont(ofSize: 11)
        statusLabel.lineBreakMode = .byTruncatingTail
        countLabel.textColor = .secondaryLabelColor
        countLabel.font = .monospacedDigitSystemFont(ofSize: 11, weight: .regular)
        countLabel.alignment = .right
        accessButton.bezelStyle = .inline
        accessButton.controlSize = .small
        accessButton.target = self
        #if APP_STORE
        // The sandboxed build indexes the folder the user allows (IndexAccess); shown until one is granted.
        accessButton.title = SiftText.title("Choose Folder to Index…")
        accessButton.action = #selector(chooseIndexFolder(_:))
        accessButton.isHidden = IndexAccess.hasGrant
        #else
        accessButton.title = SiftText.title("Grant Full Disk Access…")
        accessButton.action = #selector(openAccessSettings)
        accessButton.isHidden = true
        #endif

        undoBar.isHidden = true
        undoNotice.watch { [weak self] notice in
            self?.statusLabel.isHidden = !notice.text.isEmpty
            self?.undoBar.isHidden = notice.text.isEmpty
        }
        let bottom = NSStackView(views: [statusLabel, undoBar, accessButton, countLabel])
        bottom.orientation = .horizontal
        bottom.spacing = 8
        bottom.translatesAutoresizingMaskIntoConstraints = false
        statusLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        countLabel.setContentHuggingPriority(.required, for: .horizontal)

        let divider = NSBox()
        divider.boxType = .separator
        divider.translatesAutoresizingMaskIntoConstraints = false

        content.addSubview(top)
        content.addSubview(scroll)
        content.addSubview(divider)
        content.addSubview(bottom)
        NSLayoutConstraint.activate([
            top.topAnchor.constraint(equalTo: content.safeAreaLayoutGuide.topAnchor, constant: 6),
            top.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 12),
            top.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -12),
            scroll.topAnchor.constraint(equalTo: top.bottomAnchor, constant: 8),
            scroll.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            divider.topAnchor.constraint(equalTo: scroll.bottomAnchor),
            divider.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            divider.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            bottom.topAnchor.constraint(equalTo: divider.bottomAnchor, constant: 4),
            bottom.leadingAnchor.constraint(equalTo: content.leadingAnchor, constant: 12),
            bottom.trailingAnchor.constraint(equalTo: content.trailingAnchor, constant: -12),
            bottom.bottomAnchor.constraint(equalTo: content.bottomAnchor, constant: -5),
        ])
    }

    private func configureTable() {
        let columns: [(String, String, CGFloat, SortKey)] = [
            ("name", "Name", 280, .name),
            ("folder", "Folder", 280, .path),
            ("size", "Size", 80, .size),
            ("modified", "Modified", 140, .modified),
            ("created", "Created", 140, .created),
        ]
        for (id, title, width, key) in columns {
            let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier(id))
            column.title = SiftText.title(title)
            column.width = width
            column.minWidth = 60
            column.sortDescriptorPrototype = NSSortDescriptor(key: String(key.rawValue), ascending: true)
            if id == "size" { column.headerCell.alignment = .right }
            table.addTableColumn(column)
        }
        if !Prefs.readOnly, !Prefs.headless {
            table.autosaveName = "SiftColumns"
            table.autosaveTableColumns = true
        }
        table.style = .fullWidth
        // The rows/cells can share one backing surface. Keeping a separate
        // Core Animation layer for every text and icon retains large GPU buffers.
        table.canDrawSubviewsIntoLayer = true
        table.rowHeight = 24
        table.usesAlternatingRowBackgroundColors = true
        table.allowsMultipleSelection = true
        table.columnAutoresizingStyle = .lastColumnOnlyAutoresizingStyle
        table.dataSource = self
        table.delegate = self
        table.target = self
        table.doubleAction = #selector(openSelection(_:))
        table.onSpace = { [weak self] in self?.toggleQuickLook(nil) }
        table.onTab = { [weak self] in self?.focusSearch(nil) }
        table.onLeaveTop = { [weak self] in
            self?.table.deselectAll(nil)
            self?.focusSearch(nil)
        }
        table.onEscape = { [weak self] in self?.hide() }
        table.onReveal = { [weak self] in self?.revealSelection(nil) }
        table.onTrash = { [weak self] in self?.moveToTrash(nil) }
        table.setDraggingSourceOperationMask(.copy, forLocal: false)
        // Right-click: the shared file-row menu (FileRow.menu) on the clicked row, or on the selection when the clicked
        // row is selected (actionRows, as the Finder does); nothing on empty space.
        table.menu = fileMenu { [weak self] in
            guard let self, self.table.clickedRow >= 0 else { return [] }
            return self.actionRows().map { URL(fileURLWithPath: $0.path) }
        }
    }

    // MARK: Offscreen snapshot (verification without touching the screen)

    /// True once the current query has results applied and visible rows loaded.
    var snapshotReady: Bool {
        guard generation > 0, appliedGeneration == generation else { return false }
        let visible = table.rows(in: table.visibleRect)
        guard model.count > 0 else { return true }
        for row in visible.location..<min(visible.location + visible.length, model.count) where model.row(at: row) == nil {
            return false
        }
        return true
    }

    func prepareOffscreen(size: NSSize) {
        guard let window else { return }
        window.setFrame(NSRect(origin: NSPoint(x: -20000, y: -20000), size: size), display: false)
        window.contentView?.layoutSubtreeIfNeeded()
    }

    func applyScripted(select: Int?, sort: SortKey?, folderScope: String?, caseSensitive: Bool) {
        if caseSensitive { caseInsensitive = false; caseButton.state = .on }
        if let folderScope { scriptedFolder = folderScope }
        if let sort { sortBy(sort) }
        pendingSelection = select
    }

    private var pendingSelection: Int?
    private var scriptedFolder: String?

    /// Replays one key inside this (offscreen) window: menu shortcuts through
    /// the main menu, everything else through the window's first responder.
    /// Nothing is posted to the system event stream.
    func sendScriptedKey(_ spec: String) {
        guard let window else { return }
        if window.firstResponder == nil || window.firstResponder === window {
            window.makeFirstResponder(searchField)
        }
        if spec == "menu-state" {
            for top in NSApp.mainMenu?.items ?? [] {
                guard let menu = top.submenu, [SiftText.title("File"),SiftText.title("Search")].contains(menu.title) else { continue }
                menu.update()
                let states = menu.items.filter { !$0.isSeparatorItem }
                    .map { "\($0.title)[\($0.isEnabled ? "on" : "off")\($0.state == .on ? ",✓" : "")]" }
                fputs("menu \(menu.title): \(states.joined(separator: " "))\n", stderr)
            }
            return
        }
        if spec.hasPrefix("text:") {
            let text = String(spec.dropFirst(5))
            if let editor = searchField.currentEditor() as? NSTextView { editor.insertText(text, replacementRange: editor.selectedRange()) }
            return
        }
        var mods: NSEvent.ModifierFlags = []
        var key = spec
        while let plus = key.firstIndex(of: "+"), plus != key.startIndex {
            switch key[..<plus] {
            case "cmd": mods.insert(.command)
            case "shift": mods.insert(.shift)
            case "opt": mods.insert(.option)
            case "ctrl": mods.insert(.control)
            default: break
            }
            key = String(key[key.index(after: plus)...])
        }
        let named: [String: (String, UInt16)] = [
            "down": (String(UnicodeScalar(NSDownArrowFunctionKey)!), 125),
            "up": (String(UnicodeScalar(NSUpArrowFunctionKey)!), 126),
            "pagedown": (String(UnicodeScalar(NSPageDownFunctionKey)!), 121),
            "left": (String(UnicodeScalar(NSLeftArrowFunctionKey)!), 123),
            "delete": ("\u{7f}", 51),
            "right": (String(UnicodeScalar(NSRightArrowFunctionKey)!), 124),
            "return": ("\r", 36), "tab": ("\t", 48), "esc": ("\u{1b}", 53), "space": (" ", 49),
            "comma": (",", 43),
        ]
        let (chars, code) = named[key] ?? (key, 0)
        let fnMods: NSEvent.ModifierFlags = ["down", "up", "pagedown", "left", "right"].contains(key) ? [.function, .numericPad] : []
        guard let event = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: mods.union(fnMods), timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber, context: nil, characters: chars,
            charactersIgnoringModifiers: chars, isARepeat: false, keyCode: code) else { return }
        if mods.contains(.command), NSApp.mainMenu?.performKeyEquivalent(with: event) == true { return }
        window.sendEvent(event)
    }

    var selectedRowForTesting: Int { table.selectedRow }
    var firstResponderIsTable: Bool { window?.firstResponder === table }
    var focusForTesting: String {
        let r = window?.firstResponder
        if r === table { return "table" }
        if let editor = r as? NSText, editor.delegate === searchField { return "search" }
        return "other"
    }
    var queryForTesting: String { searchField.stringValue }

    // MARK: In-process UI self-test (`--ui-self-test`): read state, reach private action paths.

    var resultCountForTesting: Int { model.count }
    /// Settled: the latest search's results (or error) are applied.
    var searchSettledForTesting: Bool { generation > 0 && appliedGeneration == generation }
    func rowNamesForTesting(limit: Int) -> [String] {
        model.rowsNow(IndexSet(integersIn: 0..<min(limit, model.count))).map(\.name)
    }
    func rowsForTesting(limit: Int) -> [ResultRow] { model.rowsNow(IndexSet(integersIn: 0..<min(limit, model.count))) }
    var caseInsensitiveForTesting: Bool { caseInsensitive }
    var caseButtonOnForTesting: Bool { caseButton.state == .on }
    var folderVisibleForTesting: Bool { false }
    var sortForTesting: (key: SortKey?, descending: Bool) { (sortKey, sortDescending) }
    var historyForTesting: [String] { history.items }
    var searchFieldForTesting: NSSearchField { searchField }
    var hideRequestsForTesting = 0
    var cachedVisibleRowsForTesting: [ResultRow] { model.cachedRows(in: visibleRange) }
    func refreshResultsForTesting() { runSearch(preserveSelection: true) }
    func retryBackgroundRefreshForTesting() { retryIfLatest(generation, preserveSelection: true) }
    func moveSelectionForTesting(by delta: Int) { moveSelection(by: delta) }
    /// The status line as the visible window's 1 s timer would set it (the offscreen window is never visible).
    func refreshStatusForTesting() -> (state: EngineState, count: String, status: String) {
        let details = engine.indexDetails()
        observeIndex(details)
        let status = engine.status()
        engineState = status.state
        let files = Format.count(status.files)
        countLabel.stringValue = status.state == .ready ? Self.fileCountText(status.files, files) : "\(SiftText.title(status.state.label)) · \(files)"
        updateStatusLabel(details)
        return (status.state, countLabel.stringValue, undoNotice.text.isEmpty ? statusLabel.stringValue : undoNotice.text)
    }

    func writeSnapshot(to url: URL) throws {
        guard let view = window?.contentView else { return }
        view.layoutSubtreeIfNeeded()
        table.reloadData(forRowIndexes: IndexSet(integersIn: 0..<min(model.count, 60)),
                         columnIndexes: IndexSet(integersIn: 0..<table.numberOfColumns))
        // An offscreen window is never key; draw the selection as a focused window shows it.
        for row in table.selectedRowIndexes {
            table.rowView(atRow: row, makeIfNecessary: false)?.isEmphasized = true
        }
        view.displayIfNeeded()
        guard let rep = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { return }
        view.cacheDisplay(in: view.bounds, to: rep)
        // cacheDisplay skips the window's own background; paint it under the content.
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
        try out.representation(using: .png, properties: [:])?.write(to: url)
    }

    // MARK: Showing

    func toggle() {
        guard let window else { return }
        if window.isVisible && NSApp.isActive && window.isKeyWindow {
            hide()
        } else {
            show()
        }
    }

    func show() {
        guard let window, !Prefs.dryRun("show window", []) else { return }
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
        focusSearch(nil)
        startStatusUpdates()
        #if APP_STORE
        // First run: nothing is indexed until a folder is allowed, so the panel comes up once with the window.
        IndexAccess.offerOnce(for: window, engine: engine) { [weak self] in self?.indexFolderChanged($0) }
        #endif
    }

    func hide() {
        hideRequestsForTesting += 1
        if Prefs.dryRun("hide window", []) { return }
        window?.orderOut(nil)
        stopStatusUpdates()
        if window?.nextResponder === QuickPreview.shared { QuickPreview.shared.close() }
        NSApp.hide(nil)
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        hide()
        return false
    }

    func windowDidBecomeKey(_ notification: Notification) { startStatusUpdates() }
    func windowDidChangeOcclusionState(_ notification: Notification) {
        if shouldPollStatus { startStatusUpdates() } else { stopStatusUpdates() }
    }
    private var shouldPollStatus: Bool {
        window?.isVisible == true && window?.occlusionState.contains(.visible) == true
    }
    var statusPollingForTesting: Bool { statusTimer != nil }

    // MARK: Status

    private func startStatusUpdates() {
        guard shouldPollStatus else { stopStatusUpdates(); return }
        refreshStatus()
        guard statusTimer == nil else { return }
        let timer = Timer(timeInterval: 1.0, repeats: true) { [weak self] _ in self?.refreshStatus() }
        timer.tolerance = 0.5
        RunLoop.main.add(timer, forMode: .common)
        statusTimer = timer
    }

    private func stopStatusUpdates() {
        statusTimer?.invalidate()
        statusTimer = nil
    }

    /// English needs a singular; zh-Hans uses the same measure word for both.
    static func fileCountText<N: BinaryInteger>(_ n: N, _ formatted: String) -> String {
        n == 1 ? String(localized: "\(formatted) file", table: "Search") : String(localized: "\(formatted) files", table: "Search")
    }

    private func refreshStatus() {
        guard shouldPollStatus else { stopStatusUpdates(); return }
        let details = engine.indexDetails()
        observeIndex(details)
        let status = engine.status()
        engineState = status.state
        let files = Format.count(status.files)
        if status.state == .ready {
            let text = Self.fileCountText(status.files, files)
            if countLabel.stringValue != text { countLabel.stringValue = text }
        } else {
            let text = "\(SiftText.title(status.state.label)) · \(files)"
            if countLabel.stringValue != text { countLabel.stringValue = text }
        }
        #if APP_STORE
        if !IndexAccess.hasGrant { countLabel.stringValue = "" }
        #else
        accessButton.isHidden = Permissions.hasFullDiskAccess
        #endif
        updateStatusLabel(details)
    }

    private func updateStatusLabel(_ currentDetails: [String: Any]? = nil) {
        statusLabel.toolTip = nil
        let details = currentDetails ?? engine.indexDetails()
        if let problem = details["configuration_error"] as? String,!problem.isEmpty {
            statusLabel.stringValue = SiftText.title(problem);statusLabel.textColor = .systemRed;return
        }
        if let problem = details["runtime_error"] as? String,!problem.isEmpty { statusLabel.stringValue = SiftText.title(problem);statusLabel.textColor = .systemRed;return }
        #if APP_STORE
        accessButton.isHidden = IndexAccess.hasGrant
        #endif
        if let lastError {
            statusLabel.stringValue = SiftText.title(lastError)
            statusLabel.textColor = .systemRed
            return
        }
        statusLabel.textColor = .secondaryLabelColor
        #if APP_STORE
        // Nothing is indexed yet: say why and what to do, instead of "0 results" on an empty index.
        if !IndexAccess.hasGrant {
            statusLabel.stringValue = IndexAccess.explanation
            return
        }
        #endif
        if details["paused"] as? Bool == true || details["rebuild_required"] as? Bool == true {
            statusLabel.stringValue = SiftDiagnostics.summary(details)
            statusLabel.textColor = SiftDiagnostics.needsAttention(details) ? .systemOrange : .secondaryLabelColor
        } else if currentQuery.isEmpty && currentFolder.isEmpty {
            statusLabel.stringValue = String(localized: "Type to search · ↓ to results · ↩ open · ⌘R reveal · Space Quick Look · ⌘Y history", table: "Search")
        } else if appliedGeneration != generation && !backgroundSearch {
            statusLabel.stringValue = engineState == .loading || engineState == .scanning || engineState == .starting
                ? String(localized: "Searching once the index is loaded…", table: "Search") : String(localized: "Searching…", table: "Search")
        } else {
            let n = model.count
            let ms = lastQueryMillis < 10 ? String(format: "%.1f", lastQueryMillis) : String(format: "%.0f", lastQueryMillis)
            let count = Format.count(n)
            statusLabel.stringValue = n == 1
                ? String(localized: "\(count) result · \(ms) ms", table: "Search")
                : String(localized: "\(count) results · \(ms) ms", table: "Search")
            if let loosened = model.results?.loosened {
                statusLabel.stringValue += String(localized: " · Expanded folder query: \(loosened)", table: "Search")
            }
        }
        statusLabel.toolTip = statusLabel.stringValue
    }

    #if APP_STORE
    /// The status-line button, Search › Choose Folder to Index… and the first-run offer.
    @objc func chooseIndexFolder(_ sender: Any?) {
        IndexAccess.chooseAndGrant(for: window, engine: engine) { [weak self] in self?.indexFolderChanged($0) }
    }

    /// A folder was allowed (here or in Settings) or the attempt failed: the status line and the list follow.
    func indexFolderChanged(_ error: String?) {
        if let error { lastError = error; updateStatusLabel(); return }
        startStatusUpdates()
        runSearch()
    }
    #else
    @objc private func openAccessSettings() { Permissions.openFullDiskAccessSettings() }
    #endif

    // MARK: Searching

    private var currentQuery: String {
        let filters = ["","ext:pdf","ext:docx","ext:xlsx","ext:html","ext:png","ext:md"]
        let dates = ["","dm:today","dm:thisweek"]
        let sizes = ["","size:>1mb","size:>100mb"]
        return [searchField.stringValue.trimmingCharacters(in:.whitespaces),filters[max(0,typeFilter.indexOfSelectedItem)],dates[max(0,dateFilter.indexOfSelectedItem)],sizes[max(0,sizeFilter.indexOfSelectedItem)]].filter{!$0.isEmpty}.joined(separator:" ")
    }
    @objc private func filtersChanged() { runSearch() }
    func applyFiltersForTesting(type:Int,date:Int,size:Int) {
        typeFilter.selectItem(at:type);dateFilter.selectItem(at:date);sizeFilter.selectItem(at:size);filtersChanged()
    }
    var typeFilterFrameForTesting:NSRect { typeFilter.convert(typeFilter.bounds,to:window!.contentView!) }
    private func observeIndex(_ details: [String: Any]) {
        let revision = (details["index_revision"] as? NSNumber)?.uint64Value ?? 0
        guard let previous = lastIndexRevision else { lastIndexRevision = revision; return }
        guard previous != revision else { return }
        if currentQuery.isEmpty { lastIndexRevision = revision; return }
        if refreshResultsIfNeeded() { lastIndexRevision = revision }
    }
    @discardableResult private func refreshResultsIfNeeded() -> Bool {
        guard appliedGeneration == generation, !currentQuery.isEmpty else { return false }
        let now = ProcessInfo.processInfo.systemUptime
        guard now - lastBackgroundRefresh >= 2 else { return false }
        lastBackgroundRefresh = now
        runSearch(preserveSelection: true)
        return true
    }
    private var currentFolder: String { "" }
    private var visibleRange: Range<Int> {
        let visible = table.rows(in: table.visibleRect)
        let start = visible.location == NSNotFound ? 0 : max(0, visible.location)
        return start..<(start + max(1, visible.length))
    }
    private func unifiedQuery(_ query: String, folder: String) -> String {
        let folder = folder.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !folder.isEmpty else { return query }
        let escaped = folder.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"")
        return ["\"*\(escaped)*/**\"", query].filter { !$0.isEmpty }.joined(separator: " ")
    }

    func controlTextDidChange(_ obj: Notification) {
        if (obj.object as? NSControl) === searchField { historyCursor = nil }
        runSearch()
    }

    func setQuery(_ query: String) {
        searchField.stringValue = unifiedQuery(query, folder: scriptedFolder ?? "")
        scriptedFolder = nil
        runSearch()
    }
    func reportConfigurationError(_ message: String) { lastError = message; updateStatusLabel() }

    func reloadConfiguration() {
        caseInsensitive = UserDefaults.standard.object(forKey: "caseInsensitive") as? Bool ?? true
        caseButton.state = caseInsensitive ? .off : .on
        runSearch()
    }

    private func runSearch(preserveSelection:Bool = false) {
        generation += 1
        backgroundSearch = preserveSelection
        if preserveSelection { backgroundSearchesForTesting += 1 }
        let gen = generation
        let query = currentQuery
        let folder = currentFolder
        let visible = preserveSelection ? visibleRange : 0..<max(1, visibleRange.count)
        lastError = nil
        if query.isEmpty && folder.isEmpty {
            apply(nil, generation: gen, millis: 0)
            return
        }
        // Only mention a pending search if it is not near-instant (avoids flicker).
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { [weak self] in
            guard let self, self.generation == gen, self.appliedGeneration != gen, !self.backgroundSearch else { return }
            self.updateStatusLabel()
        }
        let ci = caseInsensitive
        let sortKey = sortKey
        let descending = sortDescending
        let paths = preserveSelection ? selectionPaths : []
        let all = preserveSelection && model.count > 0 && table.numberOfSelectedRows == model.count
        DispatchQueue.global(qos: .userInteractive).async { [engine, weak self] in
            let outcome = engine.search(query: query, folder: folder.isEmpty ? nil : folder, caseInsensitive: ci, background: preserveSelection)
            // Report work time, not wall time: a search typed during launch waits
            // for the index to load, and that wait is not the search's cost.
            var millis = 0.0
            var located: IndexSet?
            var prepared: [Int: [ResultRow]] = [:]
            if case .results(let set) = outcome {
                millis = set.searchMillis
                if let sortKey {
                    let started = DispatchTime.now()
                    guard engine.sort(set, by: sortKey, descending: descending) else {
                        DispatchQueue.main.async { self?.retryIfLatest(gen, preserveSelection: preserveSelection) }
                        return
                    }
                    millis += Double(DispatchTime.now().uptimeNanoseconds - started.uptimeNanoseconds) / 1e6
                }
                guard let pages = ResultModel.prepare(set, engine: engine, visible: visible) else {
                    DispatchQueue.main.async { self?.retryIfLatest(gen, preserveSelection: preserveSelection) }
                    return
                }
                prepared = pages
                if preserveSelection {
                    let visibleMatches = IndexSet(pages.flatMap { page, rows in rows.enumerated().compactMap { offset, row in paths.contains(row.path) ? page * ResultModel.pageSize + offset : nil } })
                    located = all ? IndexSet(integersIn:0..<set.count) : (visibleMatches.count == paths.count ? visibleMatches : engine.locate(set,paths:paths))
                }
            }
            DispatchQueue.main.async {
                guard let self, gen == self.generation else { return }
                switch outcome {
                case .results(let set): self.restoration = located;self.apply(set, generation: gen, millis: millis, prepared: prepared, background: preserveSelection)
                case .cancelled: self.retryIfLatest(gen, preserveSelection: preserveSelection)
                case .failed(let message):
                    self.appliedGeneration = gen
                    self.lastError = message
                    self.updateStatusLabel()
                }
            }
        }
    }

    /// Searches run on a concurrent queue and each takes a fresh cancellation token when it starts, so an
    /// older search that starts late can cancel the newest one. Only the newest search is re-run.
    private func retryIfLatest(_ gen: Int, preserveSelection: Bool = false) {
        guard gen == generation else { return }
        if preserveSelection {
            // A changing revision can invalidate sort/page reads. Do not turn
            // the 2-second passive refresh into an unbounded 100 ms query loop.
            // Keep the previous rows; the next visible status tick retries the
            // latest revision through the normal coalescing/rate limit.
            appliedGeneration = gen
            lastIndexRevision = 0
            return
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { [weak self] in
            guard let self, gen == self.generation else { return }
            self.runSearch(preserveSelection: preserveSelection)
        }
    }

    private func apply(_ results: ResultSet?, generation gen: Int, millis: Double, prepared: [Int: [ResultRow]] = [:], background: Bool = false) {
        guard gen == generation else { return }
        appliedGeneration = gen
        lastQueryMillis = millis
        let unchanged = background && model.matches(results, pages: prepared)
        model.replace(with: results, prepared: prepared)
        if !unchanged { resultReloadsForTesting += 1; table.reloadData() }
        if let restored = restoration {
            if table.selectedRowIndexes != restored { table.selectRowIndexes(restored,byExtendingSelection:false) }
            restoration = nil
        } else if model.count > 0 {
            let row = min(pendingSelection ?? 0, model.count - 1)
            pendingSelection = nil
            table.selectRowIndexes(IndexSet(integer: row), byExtendingSelection: false)
            table.scrollRowToVisible(row)
        }
        selectionPaths = model.cachedPaths(table.selectedRowIndexes)
        updateStatusLabel()
        if !unchanged { QuickPreview.shared.refresh() }
    }

    private func rowsArrived(_ range: Range<Int>) {
        selectionPaths = model.cachedPaths(table.selectedRowIndexes)
        let visible = table.rows(in: table.visibleRect)
        let lo = max(range.lowerBound, visible.location)
        let hi = min(range.upperBound, visible.location + visible.length)
        guard lo < hi else { return }
        table.reloadData(forRowIndexes: IndexSet(integersIn: lo..<hi),
                         columnIndexes: IndexSet(integersIn: 0..<table.numberOfColumns))
        if QuickPreview.shared.isVisible, table.selectedRowIndexes.contains(where: { range.contains($0) }) {
            QuickPreview.shared.refresh()
        }
    }

    /// Header clicks arrive here; menu shortcuts go through `sortBy`.
    func tableView(_ tableView: NSTableView, sortDescriptorsDidChange oldDescriptors: [NSSortDescriptor]) {
        guard !settingSortDescriptors else { return }
        let d = tableView.sortDescriptors.first
        let key = d.flatMap { UInt8($0.key ?? "") }.flatMap(SortKey.init(rawValue:))
        applySort(key, descending: !(d?.ascending ?? true))
    }

    private var settingSortDescriptors = false

    func sortBy(_ key: SortKey) {
        let descending: Bool
        if sortKey == key { descending = !sortDescending } else { descending = !(key == .name || key == .path) }
        settingSortDescriptors = true
        table.sortDescriptors = [NSSortDescriptor(key: String(key.rawValue), ascending: !descending)]
        settingSortDescriptors = false
        applySort(key, descending: descending)
    }

    private func applySort(_ key: SortKey?, descending: Bool) {
        guard key != sortKey || descending != sortDescending else { return }
        sortKey = key
        sortDescending = descending
        Prefs.set(key.map{Int($0.rawValue)},forKey:"sortKey")
        Prefs.set(descending,forKey:"sortDescending")
        runSearch()
    }

    // MARK: Keyboard in the search fields

    /// Only Cardinal's field keys are handled here; every other text-editing
    /// command (⌘⌫, ⌥⌫, ⌘←/→, ⌘↑/↓, ⌃K…) keeps its standard macOS behavior.
    func control(_ control: NSControl, textView: NSTextView, doCommandBy selector: Selector) -> Bool {
        switch selector {
        // Cardinal: ↑/↓ walk recent searches; ↓ past the newest moves into the results.
        case #selector(NSResponder.moveDown(_:)):
            if control === searchField { newerHistory() } else { enterResults() }
            return true
        case #selector(NSResponder.moveUp(_:)):
            if control === searchField { olderHistory(); return true }
            return false
        case #selector(NSResponder.moveLeft(_:)):
            return false
        case #selector(NSResponder.moveRight(_:)):
            return false
        case #selector(NSResponder.insertNewline(_:)):
            // Cardinal: ↩ in the field only commits the search (to history); it never opens a file.
            if NSApp.currentEvent?.modifierFlags.contains(.command) == true {
                revealSelection(nil)
            } else {
                history.record(searchField.stringValue)
                runSearch()
            }
            return true
        case #selector(NSResponder.insertTab(_:)):
            if control === searchField, model.count > 0 {
                window?.makeFirstResponder(table)
                return true
            }
            return false
        case #selector(NSResponder.cancelOperation(_:)):
            hide() // Cardinal: Esc hides the window and keeps the query
            return true
        default:
            return false
        }
    }

    private func olderHistory() {
        let items = history.items
        var next = (historyCursor ?? -1) + 1
        if historyCursor == nil {
            historyDraft = searchField.stringValue
            while next < items.count && items[next] == historyDraft { next += 1 }
        }
        guard next < items.count else { return }
        historyCursor = next
        showHistoryEntry(items[next])
    }

    private func newerHistory() {
        guard let cursor = historyCursor else { enterResults(); return }
        if cursor == 0 {
            historyCursor = nil
            showHistoryEntry(historyDraft)
        } else {
            historyCursor = cursor - 1
            showHistoryEntry(history.items[cursor - 1])
        }
    }

    private func showHistoryEntry(_ query: String) {
        setQuery(query)
        searchField.currentEditor()?.selectedRange = NSRange(location: query.utf16.count, length: 0)
    }

    private func enterResults() {
        guard model.count > 0 else { return }
        selectRow(0)
        window?.makeFirstResponder(table)
    }


    private func moveSelection(by delta: Int) {
        guard model.count > 0 else { return }
        let current = table.selectedRowIndexes.last ?? -1
        selectRow(min(max(current + delta, 0), model.count - 1))
    }

    private func selectRow(_ row: Int) {
        guard row >= 0, row < model.count else { return }
        table.selectRowIndexes(IndexSet(integer: row), byExtendingSelection: false)
        table.scrollRowToVisible(row)
    }

    // MARK: Table

    func numberOfRows(in tableView: NSTableView) -> Int { model.count }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard let id = tableColumn?.identifier else { return nil }
        let cell = (tableView.makeView(withIdentifier: id, owner: nil) as? NSTableCellView) ?? makeCell(id)
        let item = model.row(at: row)
        switch id.rawValue {
        case "name":
            cell.imageView?.image = item.map { IconCache.shared.icon(for: $0) }
            (cell as? NameCellView)?.show(item?.name ?? "…", highlights: item == nil ? [] : model.highlights)
        case "folder":
            #if APP_STORE
            cell.textField?.stringValue = item.map { IndexAccess.abbreviated($0.folder) } ?? ""
            #else
            cell.textField?.stringValue = item?.folder ?? ""
            #endif
        case "size":
            cell.textField?.stringValue = item.map(Format.size) ?? ""
        case "created":
            cell.textField?.stringValue = item.map { Format.date($0.ctime) } ?? ""
        default:
            cell.textField?.stringValue = item.map { Format.date($0.mtime) } ?? ""
        }
        return cell
    }

    private func makeCell(_ id: NSUserInterfaceItemIdentifier) -> NSTableCellView {
        let cell = id.rawValue == "name" ? NameCellView() : NSTableCellView()
        cell.identifier = id
        let text = NSTextField(labelWithString: "")
        text.translatesAutoresizingMaskIntoConstraints = false
        text.usesSingleLineMode = true
        text.cell?.wraps = false
        text.cell?.truncatesLastVisibleLine = true
        text.lineBreakMode = id.rawValue == "folder" ? .byTruncatingMiddle : .byTruncatingTail
        text.font = id.rawValue == "size" ? .monospacedDigitSystemFont(ofSize: 13, weight: .regular) : .systemFont(ofSize: 13)
        if id.rawValue != "name" { text.textColor = .secondaryLabelColor }
        if id.rawValue == "size" { text.alignment = .right }
        cell.addSubview(text)
        cell.textField = text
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
                text.leadingAnchor.constraint(equalTo: image.trailingAnchor, constant: 6),
            ])
        } else {
            text.leadingAnchor.constraint(equalTo: cell.leadingAnchor, constant: 2).isActive = true
        }
        NSLayoutConstraint.activate([
            text.trailingAnchor.constraint(equalTo: cell.trailingAnchor, constant: -2),
            text.centerYAnchor.constraint(equalTo: cell.centerYAnchor),
        ])
        return cell
    }

    func tableViewSelectionDidChange(_ notification: Notification) { selectionPaths = model.cachedPaths(table.selectedRowIndexes);QuickPreview.shared.refresh() }

    func tableView(_ tableView: NSTableView, pasteboardWriterForRow row: Int) -> NSPasteboardWriting? {
        guard let item = model.row(at: row) else { return nil }
        return URL(fileURLWithPath: item.path) as NSURL
    }

    // MARK: Actions

    private var selectedRows: [ResultRow] {
        var indexes = table.selectedRowIndexes
        if indexes.isEmpty, table.clickedRow >= 0 { indexes = IndexSet(integer: table.clickedRow) }
        return model.rowsNow(indexes).filter { !$0.path.isEmpty }
    }

    private func actionRows() -> [ResultRow] {
        let clicked = table.clickedRow
        if clicked >= 0, !table.selectedRowIndexes.contains(clicked) {
            return model.rowsNow(IndexSet(integer: clicked))
        }
        return selectedRows
    }

    /// The rows a command acts on, as files: the right-clicked row, or the selection (`actionRows`).
    private func actionURLs() -> [URL] { actionRows().map { URL(fileURLWithPath: $0.path) } }

    /// In verification runs, note the request instead of doing it (Prefs.dryRun; the context menu check reads it).
    private func dry(_ action: String, _ urls: [URL]) -> Bool {
        guard Prefs.dryRun(action, urls.map(\.path)) else { return false }
        requestsForTesting.append(([action] + urls.map(\.lastPathComponent)).joined(separator: " "))
        return true
    }

    // The File menu, the list's keys and the context menu (FileRow.Effects below) run these same functions.
    @objc func openSelection(_ sender: Any?) { open(actionURLs()) }

    private func open(_ urls: [URL]) {
        guard !urls.isEmpty else { NSSound.beep(); return }
        history.record(searchField.stringValue)
        if dry("open", urls) { return }
        for url in urls { NSWorkspace.shared.open(url) }
    }

    @objc func revealSelection(_ sender: Any?) { reveal(actionURLs()) }

    private func reveal(_ urls: [URL]) {
        guard !urls.isEmpty else { NSSound.beep(); return }
        history.record(searchField.stringValue)
        if dry("reveal", urls) { return }
        NSWorkspace.shared.activateFileViewerSelecting(urls)
    }

    @objc func copyPaths(_ sender: Any?) { copyPathText(actionURLs()) }

    private func copyPathText(_ urls: [URL]) {
        guard !urls.isEmpty, !dry("copy paths", urls) else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(urls.map(\.path).joined(separator: "\n"), forType: .string)
    }

    @objc func copyNames(_ sender: Any?) {
        let rows = actionRows()
        copyNameText(rows.map { URL(fileURLWithPath: $0.path) }, names: rows.map(\.name))
    }

    /// `names`: the rows' own names (the File menu); the context menu passes only the files and takes their names.
    private func copyNameText(_ urls: [URL], names: [String]? = nil) {
        guard !urls.isEmpty, !dry("copy names", urls) else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString((names ?? urls.map(\.lastPathComponent)).joined(separator: "\n"), forType: .string)
    }

    /// ⌃⇧⌘S / File › Share… / skhd's share-selection notification (AppDelegate.shareFromOutside): the system share
    /// picker for the selection, beside its row.
    @objc func shareSelection(_ sender: Any?) { share(actionURLs()) }

    /// Whether the outside ⌃⇧⌘S (skhd's notification, not a menu key) has something to share.
    var hasSelectionToShare: Bool { !table.selectedRowIndexes.isEmpty }

    private func share(_ urls: [URL]) {
        guard !urls.isEmpty else { NSSound.beep(); return }
        // A link is shared as the file it points to (AirDrop and Mail would otherwise send the link itself).
        let files = urls.map { $0.resolvingSymlinksInPath() }
        if dry("share", files) { return }
        let clicked = table.clickedRow
        Self.presentSharePicker(files, row: clicked >= 0 ? clicked : table.selectedRowIndexes.first ?? -1, in: table)
    }

    /// NSSharingServicePicker (AirDrop, Mail, Messages, WeChat…) under `row` of `table`, or under the visible list when
    /// there is no such row; the search window and Window › Space… both show it this way.
    static func presentSharePicker(_ urls: [URL], row: Int, in table: NSTableView) {
        guard !urls.isEmpty else { return }
        var anchor = table.visibleRect
        if row >= 0, row < table.numberOfRows {
            table.scrollRowToVisible(row)
            anchor = table.rect(ofRow: row).intersection(table.visibleRect)
            if anchor.isEmpty { anchor = table.visibleRect }
        }
        NSSharingServicePicker(items: urls.map { $0 as NSURL }).show(relativeTo: anchor, of: table, preferredEdge: .minY)
    }

    /// ⌘C: copies files when the table has focus, text otherwise.
    @objc func copy(_ sender: Any?) { copyFiles(actionURLs()) }

    private func copyFiles(_ urls: [URL]) {
        guard !urls.isEmpty, !dry("copy files", urls) else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.writeObjects(urls.map { $0 as NSURL })
    }

    /// ⌘⌫ / File › Move to Trash / the context menu: like the Finder, no dialog — the status line says what moved,
    /// and ⌘Z or the Undo beside it puts it back (WindowTrash: the shared FileRow.trash and UndoNotice, Sift's receipts).
    @objc func moveToTrash(_ sender: Any?) { trash(actionURLs()) }

    private func trash(_ urls: [URL]) {
        guard !urls.isEmpty, !dry("trash", urls) else { return }
        moveToTrash(urls: urls)
    }

    /// The move itself (the lifecycle self-test calls it on its own mounted volume).
    @discardableResult
    func moveToTrash(urls: [URL]) -> WindowTrash { present(WindowTrash.move(urls)) }

    /// `sift trash` moved files (AppActions): searched again, said here, and ⌘Z puts them back, as after ⌘⌫ here.
    func didRecycle(_ items: [FileActions.TrashItem], error: Error?) {
        present(WindowTrash.adopt(items, error: error))
    }

    /// Said for 8 s (30 s when something was not moved), with ⌘Z and Undo; then the index status comes back.
    @discardableResult
    private func present(_ batch: WindowTrash) -> WindowTrash {
        runSearch()
        batch.offer(on: undoNotice, lasts: batch.problem ? 30 : 8) { [weak self] result in self?.didPutBack(result) }
        return batch
    }

    var undoButtonShownForTesting: Bool { undoNotice.canUndo && !undoBar.button.isHidden }
    /// Clicks the status line's Undo as a person does (its own target and action); false when it is not shown.
    @discardableResult
    func pressUndoForTesting() -> Bool {
        guard undoButtonShownForTesting else { return false }
        return undoBar.button.sendAction(undoBar.button.action, to: undoBar.button.target)
    }

    private func didPutBack(_ result: FileActions.PutBackResult) {
        runSearch()
        let count = Format.count(result.restored.count)
        var parts = [String(localized: "Put back: \(count)", table: "Search")]
        parts += result.failed.map { "\($0.item.original.path) — \(SiftText.title($0.reason))" }
        undoNotice.say(parts.joined(separator: " · "), problem: !result.failed.isEmpty, lasts: result.failed.isEmpty ? 8 : 30)
    }

    /// `sift trash` moved files (AppActions): the list is searched again, as after the window's own Move to Trash.
    func resultsMayHaveChanged() { runSearch() }

    @objc func focusSearch(_ sender: Any?) {
        window?.makeFirstResponder(searchField)
        searchField.currentEditor()?.selectAll(nil)
    }

    @objc func toggleFolderScope(_ sender: Any?) {
        focusSearch(nil) // Compatibility with a stored shortcut; the product has one input now.
    }

    @objc func toggleCase(_ sender: Any?) {
        caseInsensitive.toggle()
        caseButton.state = caseInsensitive ? .off : .on
        Prefs.set(caseInsensitive, forKey: "caseInsensitive")
        runSearch()
    }

    @objc private func toggleCaseFromButton() {
        caseInsensitive = caseButton.state == .off
        Prefs.set(caseInsensitive, forKey: "caseInsensitive")
        runSearch()
    }

    @objc func showHistory(_ sender: Any?) {
        // A pop-up menu tracks the real mouse and keyboard: never in verification runs.
        if Prefs.dryRun("history menu", history.items) { return }
        let menu = recentSearchesMenu()
        let anchor = NSPoint(x: 0, y: historyButton.bounds.height + 4)
        menu.popUp(positioning: nil, at: anchor, in: historyButton)
    }

    private func recentSearchesMenu() -> NSMenu {
        let menu = NSMenu()
        if history.items.isEmpty {
            menu.addItem(NSMenuItem(title: String(localized: "No recent searches", table: "Search"), action: nil, keyEquivalent: ""))
        } else {
            for q in history.items.prefix(20) {
                let item = NSMenuItem(title: q, action: #selector(pickHistory(_:)), keyEquivalent: "")
                item.target = self
                menu.addItem(item)
            }
            menu.addItem(.separator())
            let clear = NSMenuItem(title: String(localized: "Clear Recent Searches", table: "Search"), action: #selector(clearHistory), keyEquivalent: "")
            clear.target = self
            menu.addItem(clear)
        }
        return menu
    }

    @objc private func pickHistory(_ item: NSMenuItem) {
        setQuery(item.title)
        focusSearch(nil)
    }

    @objc private func clearHistory() { history.clear() }

    /// `sift history clear --yes` removed the saved list (AppDelegate hears of it): drop this window's copy as
    /// the menu item does, or the next recorded search would store the old list again.
    func clearRecentSearches() {
        history.clear()
        historyCursor = nil
    }

    @objc func sortMenu(_ item: NSMenuItem) {
        if let key = SortKey(rawValue: UInt8(item.tag)) { sortBy(key) }
    }

    @objc func rescan(_ sender: Any?) {
        guard engine.details()["paused"] as? Bool != true else { reportConfigurationError(String(localized: "Indexing is paused. Resume it in Settings before rebuilding the index.", table: "Search"));return }
        engine.rescan()
        startStatusUpdates()
    }

    func validateMenuItem(_ item: NSMenuItem) -> Bool {
        // AppKit may consult the main window after the key window (for example, a sheet).
        // A background selection must never enable a command on the application menu.
        guard item.menu === table.menu || window === NSApp.keyWindow else { return false }
        switch item.action {
        case #selector(rescan(_:)): return engine.details()["paused"] as? Bool != true
        case #selector(openSelection(_:)), #selector(revealSelection(_:)), #selector(copyPaths(_:)),
             #selector(copyNames(_:)), #selector(moveToTrash(_:)), #selector(toggleQuickLook(_:)),
             #selector(openWithSelection(_:)), #selector(showFileInfo(_:)), #selector(renameSelection(_:)),
             #selector(shareSelection(_:)):
            // Main-menu shortcuts act on files only while the list has focus, so
            // ⌘⌫, ⌘R, ⌘O… in the search field stay text edits or do nothing.
            if item.menu === table.menu { return table.clickedRow >= 0 }
            return window?.firstResponder === table && !table.selectedRowIndexes.isEmpty
        case #selector(copy(_:)):
            if item.menu === table.menu { return table.clickedRow >= 0 }
            return window?.firstResponder === table && !table.selectedRowIndexes.isEmpty
        case #selector(toggleFolderScope(_:)):
            return true
        case #selector(toggleCase(_:)):
            item.state = caseInsensitive ? .off : .on
            return true
        default:
            return true
        }
    }

    // MARK: Context menu

    /// The right-click menu is the shared file-row menu (FileRow.menu: Open, Quick Look, Show in Finder | Copy, Copy
    /// Path | Move to Trash), and after it what Sift's rows also do (Open With…, Share…, Get Info, Rename…, Copy Name), each
    /// with the key it has now. Every item acts on `urls()` as taken when the menu opens, through the same functions as
    /// the File menu and the list's keys (history, verification dry runs, ⌘⌫ with no dialog and ⌘Z).
    private func fileMenu(_ urls: @escaping () -> [URL]) -> NSMenu {
        FileRow.menu(for: urls,
                     preview: { [weak self] in self?.toggleQuickLook(nil) },
                     trash: { [weak self] urls in self?.trash(urls) },
                     extra: { [weak self] urls in self?.ownMenuItems(urls) ?? [] },
                     effects: fileEffects)
    }

    private lazy var fileEffects = FileRow.Effects(
        open: { [weak self] urls in self?.open(urls) },
        reveal: { [weak self] urls in self?.reveal(urls) },
        copy: { [weak self] urls in self?.copyFiles(urls) },
        copyPaths: { [weak self] urls in self?.copyPathText(urls) })

    /// Not about the file itself, so not in FileRow's part: the product's own items (FileRow.Action, `extra`).
    private func ownMenuItems(_ urls: [URL]) -> [FileRow.Action?] {
        [FileRow.Action("openWith", String(localized: "Open With…", table: "Search")) { [weak self] in self?.openWith(urls) },
         FileRow.Action("share", String(localized: "Share…", table: "Search"), key: keyHint(#selector(shareSelection(_:)))) { [weak self] in
             self?.share(urls)
         },
         FileRow.Action("info", String(localized: "Get Info", table: "Search"), key: keyHint(#selector(showFileInfo(_:)))) { [weak self] in
             self?.info(urls)
         },
         FileRow.Action("rename", String(localized: "Rename…", table: "Search"), key: keyHint(#selector(renameSelection(_:))),
                        enabled: urls.count == 1) { [weak self] in self?.rename(urls) },
         nil,
         FileRow.Action("copyName", SiftText.title("Copy Name"), key: keyHint(#selector(copyNames(_:)))) { [weak self] in
             self?.copyNameText(urls)
         }]
    }

    /// The key an action has now (the person's own binding or the default) as a menu prints it; none when it is
    /// global or unset.
    private func keyHint(_ action: Selector) -> String {
        guard let binding = ShortcutAction.all.first(where: { $0.selector == NSStringFromSelector(action) }),
              SiftShortcuts.shared.scope(binding.id) == "app", let combo = SiftShortcuts.shared.combo(binding) else { return "" }
        return combo.display
    }

    /// The context menu as a right-click on `paths` builds it (verification runs cannot right-click): the same builder.
    func contextMenuForTesting(_ paths: [String]) -> NSMenu {
        let menu = fileMenu { paths.map { URL(fileURLWithPath: $0) } }
        menu.delegate?.menuNeedsUpdate?(menu)
        return menu
    }

    /// The right-click menu fed item by item (read-only run: each request is only noted, `requestsForTesting`).
    func contextMenuChecksForTesting() -> [String: Bool] {
        guard Prefs.readOnly, let first = rowsForTesting(limit: 2).first, let second = rowsForTesting(limit: 2).last,
              first.path != second.path else { return ["search.contextMenu.fixture": false] }
        var checks: [String: Bool] = [:]
        let name = (first.path as NSString).lastPathComponent, other = (second.path as NSString).lastPathComponent
        // Nothing under the pointer (no clicked row): the real table menu stays empty, so no menu opens.
        if let menu = table.menu {
            menu.delegate?.menuNeedsUpdate?(menu)
            checks["search.contextMenu.emptyWithoutAClickedRow"] = menu.items.isEmpty && menu.delegate is FileRowMenuFiller
        } else { checks["search.contextMenu.emptyWithoutAClickedRow"] = false }
        let menu = contextMenuForTesting([first.path])
        let ids = menu.items.map { $0.isSeparatorItem ? "-" : $0.identifier?.rawValue ?? $0.title }
        checks["search.contextMenu.isTheFileRow"] = ids == ["fileRow.open", "fileRow.quickLook", "fileRow.reveal", "-", "fileRow.copy",
            "fileRow.copyPath", "-", "fileRow.trash", "-", "fileRow.openWith", "fileRow.share", "fileRow.info", "fileRow.rename", "-",
            "fileRow.copyName"]
        func item(_ id: String, in menu: NSMenu) -> NSMenuItem? { menu.items.first { $0.identifier?.rawValue == id } }
        func asked(_ request: String, _ id: String, in menu: NSMenu) -> Bool {
            guard let item = item(id, in: menu), let action = item.action else { return false }
            let before = requestsForTesting.count
            return NSApp.sendAction(action, to: item.target, from: item) && requestsForTesting.count == before + 1
                && requestsForTesting.last == request
        }
        for (id, request) in [("fileRow.open", "open"), ("fileRow.reveal", "reveal"), ("fileRow.copy", "copy files"),
                              ("fileRow.copyPath", "copy paths"), ("fileRow.trash", "trash"), ("fileRow.openWith", "open with"),
                              ("fileRow.share", "share"),
                              ("fileRow.info", "file info"), ("fileRow.rename", "rename"), ("fileRow.copyName", "copy names")] {
            checks["search.contextMenu.\(id.dropFirst(8))ActsOnTheRow"] = asked("\(request) \(name)", id, in: menu)
        }
        // The keys shown are the ones these actions have now (Get Info ⌘I, Rename ⌥⌘R, Copy Name ⌃⇧⌘N, Share ⌃⇧⌘S by default).
        func shows(_ id: String, _ selector: Selector) -> Bool {
            guard let item = item(id, in: menu) else { return false }
            let hint = FileRow.shortcut(keyHint(selector))
            return item.keyEquivalent == hint.key && (hint.key.isEmpty || item.keyEquivalentModifierMask == hint.modifiers)
        }
        let looked = requestsForTesting.count
        if let quickLook = item("fileRow.quickLook", in: menu), let action = quickLook.action {
            _ = NSApp.sendAction(action, to: quickLook.target, from: quickLook)
        }
        checks["search.contextMenu.quickLookAsksForQuickLook"] = requestsForTesting.count == looked + 1
            && requestsForTesting.last?.hasPrefix("quick look ") == true && !QuickPreview.shared.isVisible
        checks["search.contextMenu.ownItemsShowTheirKeys"] = shows("fileRow.info", #selector(showFileInfo(_:)))
            && shows("fileRow.rename", #selector(renameSelection(_:))) && shows("fileRow.copyName", #selector(copyNames(_:)))
            && shows("fileRow.share", #selector(shareSelection(_:)))
            && item("fileRow.info", in: menu)?.keyEquivalent == "i"
        // Two rows: Rename is grey (one item at a time), the rest act on both.
        let both = contextMenuForTesting([first.path, second.path])
        both.update()
        let before = requestsForTesting.count
        checks["search.contextMenu.renameGreyForTwoRows"] = item("fileRow.rename", in: both)?.isEnabled == false
            && item("fileRow.open", in: both)?.isEnabled == true && requestsForTesting.count == before
        checks["search.contextMenu.openActsOnBothRows"] = asked("open \(name) \(other)", "fileRow.open", in: both)
        return checks
    }

    // MARK: Quick Look

    @objc func saveCurrentSearch(_ sender:Any?) {
        guard !currentQuery.isEmpty,!Prefs.dryRun("save search",[]) else { return }
        let alert = NSAlert();alert.messageText = String(localized: "Save Search", table: "Search");alert.informativeText = currentQuery
        let name = NSTextField(frame:NSRect(x:0,y:0,width:300,height:24));name.placeholderString = String(localized: "Search name", table: "Search");alert.accessoryView = name
        alert.addButton(withTitle:String(localized: "Save", table: "Search"));alert.addButton(withTitle:String(localized: "Cancel", table: "Search"))
        let query = currentQuery,folder = currentFolder,ci = caseInsensitive
        alert.beginSheetModal(for:(sender as? NSWindow) ?? window!) { result in
            guard result == .alertFirstButtonReturn else { return }
            do { try SavedSearches.add(name:name.stringValue,query:query,folder:folder,caseInsensitive:ci) } catch { NSApp.presentError(SiftText.error(error)) }
        }
    }
    @objc func showSavedSearches(_ sender:Any?) {
        guard !Prefs.dryRun("saved searches",[]) else { return }
        let menu = savedSearchesMenu()
        menu.popUp(positioning:nil,at:NSPoint(x:0,y:historyButton.bounds.height + 4),in:historyButton)
    }

    private func savedSearchesMenu() -> NSMenu {
        let menu = NSMenu()
        for saved in SavedSearches.items {
            let item = NSMenuItem(title:saved["name"] ?? "",action:#selector(pickSaved(_:)),keyEquivalent:"");item.target = self;item.representedObject = saved;menu.addItem(item)
        }
        if menu.items.isEmpty { menu.addItem(NSMenuItem(title:String(localized: "No saved searches. Save your current search to add one.", table: "Search"),action:nil,keyEquivalent:"")) }
        return menu
    }

    /// The real menu constructors, without starting a pop-up tracking session (the context menu on the first row).
    var interfaceMenusForTesting: [NSMenu] {
        let context = contextMenuForTesting(rowsForTesting(limit: 1).map(\.path))
        return [context, recentSearchesMenu(), savedSearchesMenu()]
    }
    @objc private func pickSaved(_ item:NSMenuItem) {
        typeFilter.selectItem(at:0);dateFilter.selectItem(at:0);sizeFilter.selectItem(at:0)
        if let saved = item.representedObject as? [String:String] { restoreSavedSearch(saved) };focusSearch(nil)
    }
    func restoreSavedSearch(_ saved:[String:String]) {
        typeFilter.selectItem(at:0);dateFilter.selectItem(at:0);sizeFilter.selectItem(at:0)
        caseInsensitive = saved["caseInsensitive"] != "false";caseButton.state = caseInsensitive ? .off : .on
        Prefs.set(caseInsensitive,forKey:"caseInsensitive")
        setQuery(unifiedQuery(saved["query"] ?? "", folder: saved["folder"] ?? ""))
    }
    /// ⌘I / File › Get Info (as in the Finder).
    @objc func showFileInfo(_ sender:Any?) { info(actionURLs()) }

    private func info(_ urls: [URL]) {
        guard let url = urls.first, !dry("file info", [url]), let window else { return }
        Self.presentInfo(path: url.path, in: window)
    }

    /// Get Info in the search window and in Window › Space…: one sheet, from `ProductFiles.info` (as `sift file info`).
    static func presentInfo(path: String, in window: NSWindow) {
        let name = (path as NSString).lastPathComponent
        do {
            let info = try ProductFiles.info(path)
            let kind: String
            switch info["kind"] as? String {
            case FileAttributeType.typeRegular.rawValue: kind = String(localized: "File", table: "Search")
            case FileAttributeType.typeDirectory.rawValue: kind = String(localized: "Folder", table: "Search")
            case FileAttributeType.typeSymbolicLink.rawValue: kind = String(localized: "Symbolic link", table: "Search")
            case FileAttributeType.typeSocket.rawValue: kind = String(localized: "Socket", table: "Search")
            case FileAttributeType.typeCharacterSpecial.rawValue: kind = String(localized: "Character device", table: "Search")
            case FileAttributeType.typeBlockSpecial.rawValue: kind = String(localized: "Block device", table: "Search")
            default: kind = String(localized: "Unknown", table: "Search")
            }
            let size = Format.count((info["size"] as? NSNumber)?.uint64Value ?? 0)
            let readable = info["readable"] as? Bool == true ? String(localized: "Yes", table: "Search") : String(localized: "No", table: "Search")
            let writable = info["writable"] as? Bool == true ? String(localized: "Yes", table: "Search") : String(localized: "No", table: "Search")
            let alert = NSAlert();alert.messageText = name
            alert.informativeText = (info["size"] as? NSNumber)?.uint64Value == 1
                ? String(localized: "Path: \(path)\nType: \(kind)\nSize: \(size) byte\nReadable: \(readable) · Writable: \(writable)", table: "Search")
                : String(localized: "Path: \(path)\nType: \(kind)\nSize: \(size) bytes\nReadable: \(readable) · Writable: \(writable)", table: "Search")
            alert.beginSheetModal(for:window,completionHandler:nil)
        } catch { NSApp.presentError(SiftText.error(error)) }
    }
    @objc func renameSelection(_ sender:Any?) { rename(actionURLs()) }

    private func rename(_ urls: [URL]) {
        guard urls.count == 1, let url = urls.first, !dry("rename", [url]), let window else { return }
        let alert = NSAlert();alert.messageText = String(localized: "Rename", table: "Search");alert.informativeText = String(localized: "Rename this item in its current folder. Existing files will not be replaced.", table: "Search")
        let name = NSTextField(frame:NSRect(x:0,y:0,width:330,height:24));name.stringValue = url.lastPathComponent;alert.accessoryView = name
        alert.addButton(withTitle:String(localized: "Rename", table: "Search"));alert.addButton(withTitle:String(localized: "Cancel", table: "Search"))
        alert.beginSheetModal(for: window) { [weak self] result in
            guard result == .alertFirstButtonReturn else { return }
            do { try self?.renameFile(url, to: name.stringValue) }
            catch { NSApp.presentError(SiftText.error(error)) }
        }
    }

    func renameFile(_ source: URL, to name: String) throws {
        let identity = try ProductFiles.Identity(source)
        let target = try ProductFiles.rename(source.path, to: name)
        guard target.path != source.path else { return }
        if let manager = window?.undoManager {
            manager.registerUndo(withTarget: self) { controller in
                do {
                    guard try ProductFiles.Identity(target) == identity else {
                        let message = String(localized: "A different item now occupies this path.", table: "Search")
                        controller.undoNotice.say("\(target.path) — \(message)", problem: true, lasts: 30)
                        return
                    }
                    try controller.renameFile(target, to: source.lastPathComponent)
                } catch {
                    controller.undoNotice.say("\(target.path) — \(SiftText.error(error).localizedDescription)", problem: true, lasts: 30)
                }
            }
            manager.setActionName(String(localized: "Rename", table: "Search"))
        }
        runSearch()
    }
    @objc func openWithSelection(_ sender:Any?) { openWith(actionURLs()) }

    private func openWith(_ urls: [URL]) {
        guard !urls.isEmpty, !dry("open with", urls), let window else { return }
        let panel = NSOpenPanel();panel.title = String(localized: "Choose an App to Open With", table: "Search");panel.directoryURL = URL(fileURLWithPath:"/Applications");panel.canChooseFiles = true;panel.canChooseDirectories = false;panel.allowsMultipleSelection = false;panel.allowedContentTypes = [.applicationBundle]
        panel.beginSheetModal(for:window) { result in guard result == .OK,let application = panel.url else { return };NSWorkspace.shared.open(urls,withApplicationAt:application,configuration:NSWorkspace.OpenConfiguration()) { _,error in if let error { DispatchQueue.main.async { NSApp.presentError(SiftText.error(error)) } } } }
    }
    @objc func exportResults(_ sender:Any?) {
        guard let results = model.results,!Prefs.dryRun("export results",[]) else { return }
        ResultExporter.export(engine:engine,results:results,window:window!)
    }

    /// Space / File › Quick Look: the system Quick Look panel through the shared QuickPreview module (Sources/Shared,
    /// vendor-lifecycle.py --preview). The panel shows the selected rows (several can be paged inside the panel);
    /// while it is open ↓ ↑ move the selection like Finder and the panel follows (`refresh()` on selection change).
    /// Like Finder: right-click a row that is not selected › Quick Look shows that row (`actionRows`, as Open and
    /// Copy do); otherwise the selection. The panel then follows the selection (clickedRow is back to -1 by then).
    @objc func toggleQuickLook(_ sender: Any?) {
        if dry("quick look", actionURLs()) { return }
        QuickPreview.shared.toggle(in: window, items: { [weak self] in
            guard let self else { return [] }
            return self.actionRows().map { QuickPreview.Item(URL(fileURLWithPath: $0.path)) }
        }, onKey: { [weak self] event in
            switch event.keyCode {
            case 125: self?.moveSelection(by: 1); return true
            case 126: self?.moveSelection(by: -1); return true
            default: return false
            }
        })
    }
}

/// Name cell: matched text is bold in the row's own text color (as Cardinal
/// does), so it stays readable selected or not, in light and dark.
final class NameCellView: NSTableCellView {
    private var name = ""
    private var highlights: [String] = []

    private static let truncating: NSParagraphStyle = {
        let p = NSMutableParagraphStyle()
        p.lineBreakMode = .byTruncatingTail
        return p
    }()

    override var backgroundStyle: NSView.BackgroundStyle {
        didSet { if oldValue != backgroundStyle { render() } }
    }

    func show(_ name: String, highlights: [String]) {
        self.name = name
        self.highlights = highlights
        render()
    }

    private func render() {
        let selected = backgroundStyle == .emphasized
        let base: NSColor = selected ? .alternateSelectedControlTextColor : .labelColor
        let s = NSMutableAttributedString(string: name, attributes: [
            .font: NSFont.systemFont(ofSize: 13), .foregroundColor: base,
            .paragraphStyle: Self.truncating,
        ])
        let bold = NSFont.systemFont(ofSize: 13, weight: .semibold)
        let ns = name as NSString
        for needle in highlights where !needle.isEmpty {
            var search = NSRange(location: 0, length: ns.length)
            while true {
                let r = ns.range(of: needle, options: [.caseInsensitive], range: search)
                if r.location == NSNotFound { break }
                s.addAttribute(.font, value: bold, range: r)
                let next = r.location + max(r.length, 1)
                if next >= ns.length { break }
                search = NSRange(location: next, length: ns.length - next)
            }
        }
        textField?.attributedStringValue = s
    }
}
