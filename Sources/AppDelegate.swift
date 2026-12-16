import AppKit

final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private var engine: Engine!
    private var searchWindow: SearchWindowController!
    private var settingsWindow: SettingsWindowController?
    private var spaceWindow: SpaceWindowController?
    private var hotkey: GlobalHotkey!
    private var configuration: AppConfiguration?
    /// How often settings brought in from outside (an import, another Mac through iCloud) were re-read.
    private var lifecycleReloads = 0
    private var historyObserver: NSObjectProtocol?
    private var localHistoryObserver: NSObjectProtocol?
    private var statusItem: NSStatusItem?

    static let supportDirectory: URL = {
        if let override = ProcessInfo.processInfo.environment["SIFT_SUPPORT_DIR"], !override.isEmpty {
            return URL(fileURLWithPath: override, isDirectory: true)
        }
        return FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("cyou.tianli.sift", isDirectory: true)
    }()

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Before supportDirectory is read: both runs index their own temp fixture, never the user's index.
        if CommandLine.arguments.contains("--ui-self-test") { UISelfTest.prepareEnvironment() }
        else if Prefs.laneQuiet { UISelfTest.prepareEnvironment(settle: false) }
        if Prefs.readOnly { setenv("SIFT_READONLY", "1", 1) } // snapshot runs never write the index
        #if APP_STORE
        // The sandboxed build indexes the folder the user granted: its scope is opened and config.json's root is
        // made that folder before the engine reads either.
        IndexAccess.prepare(supportDirectory: Self.supportDirectory)
        #endif
        guard let started = Engine(supportDirectory: Self.supportDirectory) else {
            NSApp.terminate(nil)
            return
        }
        engine = started
        searchWindow = SearchWindowController(engine: engine)
        hotkey = GlobalHotkey { [weak self] in self?.searchWindow.toggle() }
        SiftShortcuts.shared.primary = hotkey
        SiftShortcuts.shared.perform = { [weak self] id in self?.performShortcut(id) }
        // No system-wide shortcut until the user records one in Settings.
        if !Prefs.headless, !Prefs.readOnly, let combo = AppSettings.hotkey { hotkey.register(combo) }
        MenuBarSetting.apply = { [weak self] in self?.updateMenuBar() }
        MenuBarSetting.iconShown = { [weak self] in self?.statusItem != nil }
        // `sift trash`, `sift hotkey …`, `sift login-item …`, `sift menu-bar …`: done here by the window's own functions. A snapshot or
        // self-test run has no CLI socket (SIFT_READONLY), so nothing can reach them there.
        AppActions.install(engine: engine, hotkey: hotkey, search: searchWindow, settings: { [weak self] in self?.settingsWindow })
        if !Prefs.headless, !Prefs.readOnly, let store = Lifecycle.store() { installLifecycle(store) }
        #if APP_STORE
        // An isolated verification run answers for the open panel (IndexAccess.testGrantVariable): the folder is
        // granted to the running engine exactly as the panel's answer is.
        if !Prefs.readOnly, let folder = IndexAccess.testGrant {
            DispatchQueue.main.async { [engine] in
                if let engine, let error = IndexAccess.grant(folder, engine: engine) { fputs("store access: \(error)\n", stderr) }
            }
        }
        #else
        // `sift history clear --yes` (core/src/bin/sift.rs, prefs::clear_recent_searches) names this app's own
        // preference domain, so a test run on another domain never reaches the owner's window.
        if !Prefs.headless, !Prefs.readOnly, let domain = Bundle.main.bundleIdentifier {
            historyObserver = DistributedNotificationCenter.default().addObserver(
                forName: Notification.Name("cyou.tianli.sift.recent-searches-cleared." + domain), object: nil, queue: .main
            ) { [weak self] _ in self?.searchWindow.clearRecentSearches() }
            // skhd takes ⌃⇧⌘S system-wide; with Sift in front its script posts this (no domain suffix, no userInfo).
            // .drop: a post that arrives while Sift is in the background is thrown away, not held for the next activation.
            DistributedNotificationCenter.default().addObserver(self, selector: #selector(shareFromOutside(_:)),
                name: Self.shareSelectionNotification, object: nil, suspensionBehavior: .drop)
        }
        #endif
        NSApp.mainMenu = buildMenu()
        if !Prefs.readOnly, !Prefs.headless {
            SiftShortcuts.shared.reload();updateMenuBar()
            // The shared layer attaches 设置… once the new main menu is in place (queued by that assignment); then
            // give it the 打开设置 binding the person chose.
            DispatchQueue.main.async { SiftShortcuts.shared.applyMenus() }
        }
        localHistoryObserver = NotificationCenter.default.addObserver(forName:.init("SiftClearHistory"),object:nil,queue:.main) { [weak self] _ in self?.searchWindow.clearRecentSearches() }
        let args = ProcessInfo.processInfo.arguments
        if let i = args.firstIndex(of: "--snapshot"), i + 1 < args.count {
            runSnapshot(to: URL(fileURLWithPath: args[i + 1]), args: args)
            return
        }
        if args.contains("--ui-self-test") {
            UISelfTest.start(engine: engine, searchWindow: searchWindow, hotkey: hotkey, args: args)
            return
        }
        #if !APP_STORE
        if Prefs.lifecycleSelfTest {
            LifecycleSelfTest.start(engine: engine, searchWindow: searchWindow, hotkey: hotkey, configuration: configuration,
                                    reloads: { [weak self] in self?.lifecycleReloads ?? 0 },
                                    settings: { [weak self] in self?.settingsWindowUnshown() })
            return
        }
        #endif
        if Prefs.laneQuiet {
            searchWindow.prepareOffscreen(size: NSSize(width: 1000, height: 600))
            announceLaneReady()
            return
        }
        if !args.contains("--background") && !Prefs.headless {
            searchWindow.show()
        }
    }

    /// The「配置与更新…」window's wiring. `sift config status|export|import|sync` and `sift update check` build the same
    /// configuration from the same factory (Lifecycle) in their own process; the lifecycle self-test runs this
    /// function on its throwaway store.
    private func installLifecycle(_ store: Lifecycle.Store) {
        let config = Lifecycle.makeConfiguration(store)
        let file = store.supportDirectory.appendingPathComponent("config.json")
        // The portable settings as this app last applied or stored them. `onChange` also fires when a command only
        // turned the iCloud switch; reloading then would re-run the search and drop an open Settings window for
        // nothing, so it reloads only when what is stored differs from this. The app's own writes are noted key by
        // key (never by re-reading the store: that could take in a command's import before it was applied here).
        // `sift config set` goes through the engine without passing here; the next command then causes one re-read
        // that changes nothing.
        var applied = Lifecycle.storedValues(config)
        Prefs.didWrite = { key, value in
            guard Lifecycle.defaultsKeys.contains(key) else { return }
            if let value { applied?["defaults." + key] = value } else { applied?.removeValue(forKey: "defaults." + key) }
        }
        Prefs.didSaveIndexSettings = { [weak config] in
            guard let config, let stored = Lifecycle.storedValues(config) else { return }
            applied = (applied ?? [:]).filter { !$0.key.hasPrefix("file.") }.merging(stored.filter { $0.key.hasPrefix("file.") }) { $1 }
        }
        config.onChange = { [weak self, weak config] in
            guard let self, let config else { return }
            let stored = Lifecycle.storedValues(config)
            guard !Lifecycle.same(stored, applied) else { return }
            // The engine saves what it is handed, so it is only handed index settings that differ from the ones
            // it already has: a rewrite of an unchanged config.json could land on top of a command's next import.
            let index: ([String: Any]?) -> [String: Any]? = { $0?.filter { $0.key.hasPrefix("file.") } }
            let indexChanged = !Lifecycle.same(index(stored), index(applied))
            let previousShortcut = self.hotkey.combo
            if let combo = AppSettings.hotkey {
                if !self.hotkey.register(combo) {
                    AppSettings.hotkey = previousShortcut
                    self.searchWindow.reportConfigurationError(String(localized: "The imported shortcut is in use. The previous shortcut was kept.", table: "Settings"))
                }
            } else { self.hotkey.unregister() }
            self.searchWindow.reloadConfiguration()
            #if APP_STORE
            // Whatever arrived, the index root stays the folder granted on this Mac (the root is not among this
            // build's portable settings; this also covers a config.json written by hand or by an older build).
            IndexAccess.enforceRoot(in: file)
            #endif
            if indexChanged, let data = try? Data(contentsOf: file) {
                let previous = self.engine.settingsJSON()
                if let error = self.engine.updateSettings(data) {
                    if let previous { try? previous.write(to: file, options: .atomic) }
                    self.searchWindow.reportConfigurationError(String(localized: "Settings could not be applied. The previous search scope was kept: \(SiftText.title(error))", table: "Settings"))
                }
            }
            if let data = try? Data(contentsOf: store.supportDirectory.appendingPathComponent("runtime.json")),
               let runtime = (try? JSONSerialization.jsonObject(with:data)) as? [String:Any] {
                var request:[String:Any] = ["action":"set"]
                for key in ["auto_repair","auto_snapshot"] { if let value = runtime[key] as? Bool { request[key] = value } }
                _ = self.engine.control(request)
            }
            self.settingsWindow?.reloadConfiguration()
            SiftShortcuts.shared.reload()
            self.updateMenuBar()
            // After the engine saved its normalized copy, so that rewrite is not taken for another change.
            applied = Lifecycle.storedValues(config)
            self.lifecycleReloads += 1
        }
        configuration = config
        #if APP_STORE
        // No「配置与更新…」window in the Mac App Store build: the App Store delivers its updates. The settings still
        // travel: Settings has the iCloud switch and Export / Import (StoreConfiguration), on this same object.
        config.start()
        StoreConfiguration.current = config
        #else
        let settings = settingsWindowUnshown()
        AppLifecycleUI.shared.productGroups = { [weak settings] in settings?.groups() ?? [] }
        AppLifecycleUI.shared.willShow = { [weak settings] in settings?.showSystemSettings() }
        AppLifecycleUI.shared.canInstallUpdate = { [weak self] in
            guard let self else { return false };let d = self.engine.details()
            return Lifecycle.installable(d)
        }
        // A first launch checks the HTTPS feed once a day (the shared default is off); a choice made in Settings or
        // with `sift update options` is never changed. Only a build with AppUpdateFeedURL is affected.
        AppUpdateFeed.seedDailyCheck(bundleID: Bundle.main.bundleIdentifier ?? Lifecycle.productID, bundle: Lifecycle.hostBundle)
        AppLifecycleUI.install(name: Lifecycle.name, configuration: config, updateSource: Lifecycle.updateSource)
        // Standard settings entry: ⌘, 设置… opens Sift's own Settings window (language row first); the shared window
        // stays in the app menu as 配置与更新….
        AppLifecycleUI.useSettings { [weak self] in self?.showSettings(nil) }
        // Closing the windows keeps Sift in the menu bar (shared MenuBarResident, installed by updateMenuBar once the
        // icon is shown). No drop-down shortcut: it is an action menu, and those get none (本人 2026-10-20).
        // `sift config sync` and `sift config import` run in another process. The running window follows them (the
        // switch, the status line, the imported settings); the command stays the only writer of the switch.
        AppLifecycleCLI.follow(config)
        #endif
    }

    /// `-lane_quiet YES`: the window is built and laid out but never shown. Ready is logged once the index
    /// answers `ready` and the status line shows its count, which is what a background launch gives the user.
    private func announceLaneReady() {
        guard searchWindow.refreshStatusForTesting().state == .ready else {
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.01) { [weak self] in self?.announceLaneReady() }
            return
        }
        searchWindow.window?.contentView?.layoutSubtreeIfNeeded()
        MainActor.assumeIsolated { LaneSignal.ready("search") }
    }

    /// `--snapshot out.png --query q [--select n] [--sort size] [--folder q] [--case] [--dark|--light]`:
    /// renders the search window offscreen and exits without saving the index.
    private func runSnapshot(to url: URL, args: [String]) {
        func value(_ flag: String) -> String? {
            args.firstIndex(of: flag).flatMap { $0 + 1 < args.count ? args[$0 + 1] : nil }
        }
        hotkey.unregister()
        if args.contains("--dark") { NSApp.appearance = NSAppearance(named: .darkAqua) }
        if args.contains("--light") { NSApp.appearance = NSAppearance(named: .aqua) }
        if args.contains("--settings") {
            let settings = SettingsWindowController(engine: engine, hotkey: hotkey)
            DispatchQueue.main.asyncAfter(deadline: .now() + 1) {
                do { try settings.writeSnapshot(to: url) } catch { fputs("\(error)\n", stderr) }
                exit(0)
            }
            return
        }
        if let folder = value("--space") {
            // The Space window measuring `folder`, drawn when its walk is done.
            let space = SpaceWindowController()
            spaceWindow = space
            space.prepareOffscreen(size: NSSize(width: 900, height: 580))
            space.start(folder)
            var waited = 0.0
            Timer.scheduledTimer(withTimeInterval: 0.2, repeats: true) { timer in
                waited += 0.2
                guard space.doneForTesting || waited > 300 else { return }
                timer.invalidate()
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) {
                    do { try space.writeSnapshot(to: url) } catch { fputs("\(error)\n", stderr) }
                    fputs("space: rows=\(space.rowNamesForTesting)\n", stderr)
                    exit(0)
                }
            }
            return
        }
        searchWindow.prepareOffscreen(size: NSSize(width: 1000, height: 600))
        (NSApp as? OffscreenApplication)?.inputWindow = searchWindow.window
        searchWindow.applyScripted(
            select: value("--select").flatMap(Int.init),
            sort: value("--sort").flatMap { ["name": .name, "path": .path, "size": .size, "modified": .modified, "created": .created][$0] },
            folderScope: value("--folder"),
            caseSensitive: args.contains("--case"))
        searchWindow.setQuery(value("--query") ?? "")
        // `--keys down,down,cmd+2,text:abc`: replayed in the offscreen window after results load.
        var keys = value("--keys").map { $0.split(separator: ",").map(String.init) } ?? []
        var waited = 0.0
        Timer.scheduledTimer(withTimeInterval: 0.2, repeats: true) { [weak self] timer in
            waited += 0.2
            guard let self, self.searchWindow.snapshotReady || waited > 60 else { return }
            if !keys.isEmpty {
                let key = keys.removeFirst()
                self.searchWindow.sendScriptedKey(key)
                fputs("key \(key) -> row \(self.searchWindow.selectedRowForTesting) focus \(self.searchWindow.focusForTesting) query \"\(self.searchWindow.queryForTesting)\"\n", stderr)
                return
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) {
                do { try self.searchWindow.writeSnapshot(to: url) } catch { fputs("\(error)\n", stderr) }
                #if APP_STORE
                // The sandboxed build can only write the picture inside its container; the same facts as text.
                let shown = self.searchWindow.refreshStatusForTesting()
                fputs("snapshot: results=\(self.searchWindow.resultCountForTesting) rows=\(self.searchWindow.rowNamesForTesting(limit: 5))"
                      + " status=\"\(shown.status)\" count=\"\(shown.count)\" state=\(shown.state)\n", stderr)
                #endif
                exit(0)
            }
            timer.invalidate()
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        searchWindow.show()
        return false
    }

    /// Activated by an app launcher (e.g. Hammerspoon right ⌘ + C → launchOrFocus),
    /// ⌘Tab or the Dock while the search window was put away with Esc: bring it back.
    static let shareSelectionNotification = Notification.Name("cyou.tianli.sift.share-selection")

    /// skhd's ⌃⇧⌘S: the same shareSelection as File › Share…, only while Sift is the active app, the search window is the
    /// key window and the list has a selection; otherwise nothing happens.
    @objc private func shareFromOutside(_ notification: Notification) {
        guard Thread.isMainThread else { DispatchQueue.main.async { [weak self] in self?.shareFromOutside(notification) }; return }
        guard NSApp.isActive, let window = searchWindow?.window, window.isKeyWindow, searchWindow.hasSelectionToShare else { return }
        searchWindow.shareSelection(nil)
    }

    func applicationDidBecomeActive(_ notification: Notification) {
        guard !Prefs.readOnly, !Prefs.headless, !Prefs.lifecycleSelfTest, let searchWindow else { return }
        if !NSApp.windows.contains(where: { $0.isVisible && !($0 is NSPanel) }) {
            searchWindow.show()
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    func applicationWillTerminate(_ notification: Notification) {
        hotkey?.unregister()
        engine?.shutdown() // saves index changes
        if Prefs.laneQuiet { UISelfTest.cleanupFixture() }
    }

    @objc func showSettings(_ sender: Any?) {
        if Prefs.dryRun("show settings", []) { return }
        settingsWindowUnshown().present()
    }

    /// The Settings window object the menu item presents, built and loaded but not shown (the lifecycle self-test
    /// reads from it what an open Settings window would show after a command).
    private func settingsWindowUnshown() -> SettingsWindowController {
        if let settingsWindow { return settingsWindow }
        let window = SettingsWindowController(engine: engine, hotkey: hotkey)
        window.onSelectQuery = { [weak self] query in self?.searchWindow.setQuery(query);self?.searchWindow.show() }
        window.onSelectSaved = { [weak self] saved in self?.searchWindow.restoreSavedSearch(saved);self?.searchWindow.show() }
        window.onSaveCurrentSearch = { [weak self] parent in self?.searchWindow.saveCurrentSearch(parent) }
        #if APP_STORE
        window.onIndexFolderChange = { [weak self] in self?.searchWindow.indexFolderChanged($0) }
        #endif
        settingsWindow = window
        return window
    }

    @objc func showSearch(_ sender: Any?) { searchWindow.show() }
    /// Window › Space…: the same walk as `sift space`, one folder at a time.
    @objc func showSpace(_ sender: Any?) {
        let window = spaceWindow ?? SpaceWindowController()
        spaceWindow = window
        window.show()
    }
    @objc func showHelp(_ sender: Any?) { settingsWindowUnshown().showHelp() }
    @objc private func toggleIndex(_ sender:Any?) {
        let paused = engine.details()["paused"] as? Bool == true
        _ = engine.control(["action":paused ? "resume" : "pause"])
        settingsWindow?.showSystemSettings();updateMenuBar()
    }
    private func updateMenuBar() {
        guard !Prefs.readOnly,!Prefs.headless,!Prefs.lifecycleSelfTest else { return }
        guard MenuBarSetting.on else {
            if let item = statusItem { NSStatusBar.system.removeStatusItem(item) };statusItem = nil;return
        }
        if statusItem == nil { statusItem = NSStatusBar.system.statusItem(withLength:NSStatusItem.squareLength);statusItem?.button?.image = NSImage(systemSymbolName:"magnifyingglass",accessibilityDescription:"Sift") }
        #if !APP_STORE
        // 常驻菜单栏: only with the icon shown, whose drop-down holds the real Quit (⌘Q then just closes the windows).
        MenuBarResident.install()
        #endif
        let menu = statusItem?.menu ?? NSMenu()
        menu.delegate = self;refreshStatusMenu(menu);statusItem?.menu = menu
    }
    func menuNeedsUpdate(_ menu:NSMenu) {
        if menu === statusItem?.menu { refreshStatusMenu(menu) }
    }
    private func refreshStatusMenu(_ menu:NSMenu) {
        menu.removeAllItems()
        let details = engine.details()
        let state = item(SiftDiagnostics.summary(details),nil);state.isEnabled = false;menu.addItem(state)
        menu.addItem(item(String(localized: "Open Sift", table: "Settings"),#selector(showSearch(_:)),target:self))
        menu.addItem(item(details["paused"] as? Bool == true ? String(localized: "Resume Indexing", table: "Settings") : String(localized: "Pause Indexing", table: "Settings"),#selector(toggleIndex(_:)),target:self))
        #if APP_STORE
        menu.addItem(item(String(localized: "Settings…", table: "Settings"),#selector(showSettings(_:)),target:self))
        #else
        menu.addItem(AppLifecycleUI.settingsMenuItem()) // the same 设置… as ⌘, in the app menu
        #endif
        menu.addItem(.separator());menu.addItem(item(String(localized: "Quit Sift", table: "Settings"),#selector(NSApplication.terminate(_:)),"q"))
    }
    private func performShortcut(_ id:String) {
        if id == "show" { searchWindow.toggle();return }
        guard let action = ShortcutAction.all.first(where:{$0.id == id}) else { return }
        if action.fileAction, searchWindow.focusForTesting != "table" || searchWindow.window?.isKeyWindow != true || !NSApp.isActive { NSSound.beep();return }
        if !action.fileAction && id != "settings" && id != "help" { searchWindow.show() }
        let menuItem = NSMenuItem(title:action.title,action:NSSelectorFromString(action.selector),keyEquivalent:"");menuItem.tag = action.tag
        if id == "settings" { showSettings(nil) } else if id == "help" { showHelp(nil) }
        else { _ = searchWindow.perform(NSSelectorFromString(action.selector),with:menuItem) }
    }

    // MARK: Menu

    private func item(_ title: String, _ action: Selector?, _ key: String = "",
                      _ mods: NSEvent.ModifierFlags = .command, target: AnyObject? = nil, tag: Int = 0) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: key)
        item.keyEquivalentModifierMask = mods
        item.target = target
        item.tag = tag
        return item
    }

    private func buildMenu() -> NSMenu {
        let main = NSMenu()

        let app = NSMenu(title: "Sift")
        app.addItem(item(String(localized: "About Sift", table: "Settings"), #selector(NSApplication.orderFrontStandardAboutPanel(_:)), ""))
        #if APP_STORE
        // The Store build has no shared lifecycle layer: 设置… (⌘,) is the shared store entry (store/StoreLanguage.swift).
        app.addItem(.separator())
        app.addItem(StoreSettingsEntry.menuItem(target: self, action: #selector(showSettings(_:))))
        app.addItem(.separator())
        #endif
        // Otherwise the shared standard settings entry (AppLifecycleUI.useSettings) puts 设置… (⌘, → this app's
        // Settings window), 配置与更新…, 检查更新… and a separator right after About, and keeps them there.
        app.addItem(item(String(localized: "Hide Sift", table: "Settings"), #selector(NSApplication.hide(_:)), "h"))
        app.addItem(item(String(localized: "Hide Others", table: "Settings"), #selector(NSApplication.hideOtherApplications(_:)), "h", [.command, .option]))
        app.addItem(item(String(localized: "Show All", table: "Settings"), #selector(NSApplication.unhideAllApplications(_:))))
        app.addItem(.separator())
        app.addItem(item(String(localized: "Quit Sift", table: "Settings"), #selector(NSApplication.terminate(_:)), "q"))

        let file = NSMenu(title: String(localized: "File", table: "Settings"))
        file.addItem(item(String(localized: "Open", table: "Settings"), #selector(SearchWindowController.openSelection(_:)), "o"))
        file.addItem(item(String(localized: "Show in Finder", table: "Settings"), #selector(SearchWindowController.revealSelection(_:)), "r"))
        file.addItem(item(String(localized: "Open With…", table: "Settings"),#selector(SearchWindowController.openWithSelection(_:))))
        // ⌃⇧⌘S: the system share picker (the key comes from ShortcutAction "share").
        file.addItem(item(String(localized: "Share…", table: "Settings"), #selector(SearchWindowController.shareSelection(_:)), "s", [.command, .control, .shift]))
        // ⌘I = Get Info, as in the Finder (the key comes from ShortcutAction "info"; Match Case has no key now).
        file.addItem(item(String(localized: "Get Info", table: "Settings"),#selector(SearchWindowController.showFileInfo(_:)), "i"))
        file.addItem(item(String(localized: "Rename…", table: "Settings"),#selector(SearchWindowController.renameSelection(_:))))
        // Space previews (list only); no menu key, so Space in the search field stays a space.
        file.addItem(item(String(localized: "Quick Look", table: "Settings"), #selector(SearchWindowController.toggleQuickLook(_:)), "", []))
        file.addItem(.separator())
        file.addItem(item(String(localized: "Move to Trash", table: "Settings"), #selector(SearchWindowController.moveToTrash(_:)),
                          String(UnicodeScalar(NSBackspaceCharacter)!)))
        file.addItem(.separator())
        file.addItem(item(String(localized: "Close Window", table: "Settings"), #selector(NSWindow.performClose(_:)), "w"))

        let edit = NSMenu(title: String(localized: "Edit", table: "Settings"))
        edit.addItem(item(String(localized: "Undo", table: "Settings"), Selector(("undo:")), "z"))
        edit.addItem(item(String(localized: "Redo", table: "Settings"), Selector(("redo:")), "Z"))
        edit.addItem(.separator())
        edit.addItem(item(String(localized: "Cut", table: "Settings"), #selector(NSText.cut(_:)), "x"))
        edit.addItem(item(String(localized: "Copy", table: "Settings"), #selector(NSText.copy(_:)), "c"))
        edit.addItem(item(String(localized: "Paste", table: "Settings"), #selector(NSText.paste(_:)), "v"))
        edit.addItem(item(String(localized: "Select All", table: "Settings"), #selector(NSText.selectAll(_:)), "a"))
        edit.addItem(.separator())
        edit.addItem(item(String(localized: "Copy Path", table: "Settings"), #selector(SearchWindowController.copyPaths(_:)), "C"))
        // ⌃⇧⌘N = "copy file names" in Finder (Hammerspoon, right ⌥ + N): same key here.
        edit.addItem(item(String(localized: "Copy Name", table: "Settings"), #selector(SearchWindowController.copyNames(_:)), "n", [.command, .control, .shift]))

        let search = NSMenu(title: String(localized: "Search", table: "Settings"))
        search.addItem(item(String(localized: "Find", table: "Settings"), #selector(SearchWindowController.focusSearch(_:)), "f"))
        search.addItem(item(String(localized: "Focus Search Field", table: "Settings"), #selector(SearchWindowController.focusSearch(_:)), "l"))
        // ⌘Y opens history, as in Safari and Chrome.
        search.addItem(item(String(localized: "Recent Searches", table: "Settings"), #selector(SearchWindowController.showHistory(_:)), "y"))
        search.addItem(item(String(localized: "Saved Searches", table: "Settings"),#selector(SearchWindowController.showSavedSearches(_:))))
        search.addItem(item(String(localized: "Save Current Search…", table: "Settings"),#selector(SearchWindowController.saveCurrentSearch(_:))))
        search.addItem(item(String(localized: "Export Search Results…", table: "Settings"),#selector(SearchWindowController.exportResults(_:))))
        search.addItem(.separator())
        search.addItem(item(String(localized: "Match Case", table: "Settings"), #selector(SearchWindowController.toggleCase(_:)), ""))
        search.addItem(.separator())
        let sorts: [(String, SortKey)] = [(String(localized: "Sort by Name", table: "Settings"), .name), (String(localized: "Sort by Folder", table: "Settings"), .path),
                                          (String(localized: "Sort by Size", table: "Settings"), .size), (String(localized: "Sort by Date Modified", table: "Settings"), .modified),
                                          (String(localized: "Sort by Date Created", table: "Settings"), .created)]
        for (i, (title, key)) in sorts.enumerated() {
            search.addItem(item(title, #selector(SearchWindowController.sortMenu(_:)), String(i + 1),
                                tag: Int(key.rawValue)))
        }
        search.addItem(.separator())
        search.addItem(item(String(localized: "Rebuild Index", table: "Settings"), #selector(SearchWindowController.rescan(_:)), "R"))
        #if APP_STORE
        search.addItem(item(String(localized: "Choose Folder to Index…", table: "Settings"), #selector(SearchWindowController.chooseIndexFolder(_:)), ""))
        #endif

        let window = NSMenu(title: String(localized: "Window", table: "Settings"))
        window.addItem(item(String(localized: "Search Window", table: "Settings"), #selector(showSearch(_:)), "0", target: self))
        window.addItem(item(String(localized: "空间…"), #selector(showSpace(_:)), target: self))
        window.addItem(item(String(localized: "Minimize", table: "Settings"), #selector(NSWindow.performMiniaturize(_:)), "m"))
        window.addItem(item(String(localized: "Zoom", table: "Settings"),#selector(NSWindow.performZoom(_:))))
        NSApp.windowsMenu = window
        let help = NSMenu(title:String(localized: "Help", table: "Settings"))
        help.addItem(item(String(localized: "User Guide and Shortcuts", table: "Settings"),#selector(showHelp(_:)),target:self))
        NSApp.helpMenu = help
        for menu in [app, file, edit, search, window, help] {
            let holder = NSMenuItem()
            holder.submenu = menu
            main.addItem(holder)
        }
        SiftText.menu(main)
        return main
    }
}
