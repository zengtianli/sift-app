// Shared application support.
// 由 vendor-lifecycle.py --undo 分发到各产品；不要在产品里改副本）。
//
// ~/Apps/docs/owner-standard.md 第 6 条（照访达、Clip）：能撤回的不弹确认框，办完在状态行说一句“已移到废纸篓 3 项 · ⌘Z 放回”，旁边一个「撤销」。
// 「撤销」和 ⌘Z（菜单「编辑 → 撤销」）是同一步、只跑一次。抽自 Sift 两个窗口（AppActions.swift 的 WindowTrash）和 Lumen（UndoOffer.swift），取两份的并集：
//   · 说完的话可以只留几秒，过了回到状态行平时那一句（Sift 搜索窗：8 秒，有问题的 30 秒）；也可以一直留到状态行说了别的（Lumen、Sift 空间窗）。
//   · 有问题（有几项没办成）的那句是红字。说了别的、过了时间、换了文件夹：「撤销」收起，⌘Z 照样能撤。
//   · 「撤销」：这一步在撤销栈顶就是 ⌘Z 本身（undo()，重做也照 ⌘Z）；不在栈顶就从栈里摘掉它再办，⌘Z 不会再撤一遍。
// Lumen 报的坑（2026-11-27）在这里一次处理（本机 macOS 27.3 实测，见 README 同名一条）：
//   · 撤销管理器还开着组的时候（离屏自检从头到尾不结束事件；同一个事件里先后登记了几步），undo() 会把同组别的步骤一起撤；
//     removeAllActions(withTarget:) 摘得掉这一步，但那一组还开着：canUndo 仍为真、菜单上还挂着这一步的名字，点了撤的是同组别的步骤。
//     所以组开着时「撤销」不调 undo()，只办这一步、把它摘掉；每一步只跑一次（同组被 ⌘Z 带着再撤一次也不会再办）。
//   · 离屏整套自检：自动开的组在主线程的 Swift 任务里（await 着跑的自检）转运行循环、发事件都关不上，手动 endUndoGrouping() 会让下一次登记
//     崩（同步环境）或卡死（任务里），所以不去关它：每项开头 `UndoNotice.clearForSelfTest(撤销管理器)` 清空撤销栈（连开着的组），
//     这一项的步骤自成一组，不和前面几项混（Lumen 自检原来就这样做；只在自检里用）。
//
// 用法（AppKit，状态栏一行）：
//   let notice = UndoNotice(undoManager: { [weak self] in self?.window?.undoManager })
//   let bar = UndoNoticeBar(notice: notice)      // NSStackView：说的话 + 「撤销」；要分开排就拿 bar.label、bar.button
//   notice.offer(result.summary, name: FileRowText.trash, problem: !result.failed.isEmpty, lasts: 8) { 放回、刷新；notice.say(UndoNoticeText.restored(n)) }
//   notice.say("别的话")            // 状态行说了别的：「撤销」收起，⌘Z 照样能撤
//   notice.rest("已索引 12 万个文件")  // 状态行平时那一句：说的话过了 lasts 秒回到它；说着话的时候改它不打断
//   notice.clear()                  // 换了文件夹、换了页：说的话和「撤销」收掉（⌘Z 照样能撤）
// 移到废纸篓配 FileRow：FileRow.trash(urls, undo: nil, effects: 自己的) { r in notice.offer(r.summary, name: FileRowText.trash) { … effects.putBack(r.moved) … } }
//   （undo 给 nil：这一步由 offer 登记，不要两边都登记）。
// SwiftUI：@StateObject var notice = UndoNotice()；UndoNoticeLine(notice: notice)；登记到窗口的撤销管理器给 offer(…, on: undoManager)
//   （@Environment(\.undoManager)）；或者 BatchToast(text: notice.text, undo: notice.canUndo ? { notice.undo() } : nil)。
// 自检：产品 `--self-test` 里 `checks.merge(UndoNotice.selfTest()) { $1 }`（自己的撤销管理器、离屏，不碰窗口）；
//   产品自己核“⌘⌫ 后状态行有数、有「撤销」，⌘Z / 「撤销」各放回一次”时，每项开头 `UndoNotice.clearForSelfTest(窗口的 undoManager)`。
import AppKit
import SwiftUI

enum UndoNoticeText {
    /// 产品自己在 App 里切语言的，把它换成自己的判断。
    static var chinese: () -> Bool = { (Bundle.main.preferredLocalizations.first ?? Locale.preferredLanguages.first ?? "zh").hasPrefix("zh") }
    static func pick(_ zh: String, _ en: String) -> String { chinese() ? zh : en }
    static var undo: String { pick("撤销", "Undo") }
    /// “已移出 3 项 · ⌘Z 撤销”（和网页桥 files.js 同一句）。`verb` / `english` 换动词：“隐藏”/“Hid”、“归档”/“Archived”。
    static func done(_ count: Int, verb: String = "移出", english: String = "Removed", undoable: Bool = true) -> String {
        pick("已\(verb) \(count) 项" + (undoable ? " · ⌘Z 撤销" : ""), "\(english) \(count)" + (undoable ? " · ⌘Z to undo" : ""))
    }
    static func restored(_ count: Int) -> String { pick("已恢复 \(count) 项", "Restored \(count)") }
    static func failed(_ count: Int, _ why: String) -> String { pick("\(count) 项没办成：\(why)", "\(count) failed: \(why)") }
}

/// 登记进撤销管理器的一步：⌘Z 和「撤销」都走它，只跑一次。
/// 用选择子登记、把自己当 object 交给撤销管理器留着（它不留 target）；不用带闭包的泛型 registerUndo（BatchUndo 同一条注：macOS 26 上撤销那一下会崩）。
@MainActor final class UndoNoticeStep: NSObject {
    let name: String
    private(set) weak var manager: UndoManager?
    private let restore: @MainActor () -> Void
    /// 已经办过（⌘Z 或「撤销」）：再来一次什么都不做。
    private(set) var done = false
    var onRun: (@MainActor (UndoNoticeStep) -> Void)?
    private static var latestKey = 0

    init(name: String, manager: UndoManager?, restore: @escaping @MainActor () -> Void) {
        self.name = name; self.manager = manager; self.restore = restore
    }

    func register() {
        guard let manager else { return }
        // groupsByEvent 关着、又没开组时直接登记会抛异常：自己包一组
        let own = !manager.groupsByEvent && manager.groupingLevel == 0
        if own { manager.beginUndoGrouping() }
        manager.registerUndo(withTarget: self, selector: #selector(fire(_:)), object: self)
        manager.setActionName(name)
        if own { manager.endUndoGrouping() }
        objc_setAssociatedObject(manager, &Self.latestKey, UndoNoticeWeak(self), .OBJC_ASSOCIATION_RETAIN_NONATOMIC)
    }

    @objc func fire(_ sender: Any?) { run() }

    func run() {
        guard !done else { return }
        done = true
        onRun?(self)
        restore()
    }

    /// 撤销栈顶就是这一步：组都关着、栈顶的名字是它、这个撤销管理器上最后一次经这里登记的是它、没在撤销重做的半中间。
    var onTop: Bool {
        guard let manager, !done, manager.groupingLevel == 0, manager.canUndo, !manager.isUndoing, !manager.isRedoing,
              manager.undoActionName == name else { return false }
        return (objc_getAssociatedObject(manager, &Self.latestKey) as? UndoNoticeWeak)?.step === self
    }

    /// 「撤销」：在栈顶就是 ⌘Z（undo()）；不在栈顶、或组还开着，就摘掉这一步、直接办（只办这一步，同组别的不动）。
    func undoNow() {
        guard !done else { return }
        if let manager, onTop {
            manager.undo()
            if done { return }
        }
        manager?.removeAllActions(withTarget: self)
        run()
    }
}

private final class UndoNoticeWeak: NSObject {
    weak var step: UndoNoticeStep?
    init(_ step: UndoNoticeStep) { self.step = step }
}

/// 状态行那一句和「撤销」：说什么、红不红、「撤销」出不出。AppKit 用 `UndoNoticeBar` 显示，SwiftUI 用 `UndoNoticeLine` 或自己读这几个值。
@MainActor final class UndoNotice: NSObject, ObservableObject {
    @Published private(set) var text = ""
    @Published private(set) var problem = false
    /// 「撤销」现在出不出：说的是一步还没撤的事。
    @Published private(set) var canUndo = false
    /// 「撤销」作用的那一步（说了别的、过了时间、清掉之后是 nil；那一步照样在 ⌘Z 上）。
    private(set) var step: UndoNoticeStep?
    /// 登记到哪个撤销管理器（窗口的）；`offer(…, on:)` 给了就用给的。
    var undoManager: () -> UndoManager?
    /// 过几秒收起说的话（测试换成手动的）。
    var schedule: (TimeInterval, @escaping @MainActor () -> Void) -> Void = { delay, run in
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) { MainActor.assumeIsolated { run() } }
    }
    private var resting = (text: "", problem: false)
    private var speaking = false
    private var token = 0
    private var watchers: [@MainActor (UndoNotice) -> Void] = []

    init(undoManager: @escaping () -> UndoManager? = { nil }) { self.undoManager = undoManager }

    /// 说一句办完的事，登记 ⌘Z，旁边出「撤销」。`name` 是菜单「编辑 → 撤销 …」里的名字。
    /// `lasts` 秒后这句话和「撤销」收起、回到 `rest` 那一句（nil = 一直留到说了别的）。`restore` 只跑一次（⌘Z 或「撤销」）。
    @discardableResult
    func offer(_ text: String, name: String, problem: Bool = false, lasts: TimeInterval? = nil, on manager: UndoManager? = nil,
               restore: @escaping @MainActor () -> Void) -> UndoNoticeStep {
        let step = UndoNoticeStep(name: name, manager: manager ?? undoManager(), restore: restore)
        step.onRun = { [weak self] ran in self?.stepRan(ran) }
        step.register()
        speak(text, problem: problem, lasts: lasts, step: step)
        return step
    }

    /// 状态行说别的（没有撤销的话：结果、出错、进度）：「撤销」收起，⌘Z 照样能撤。
    func say(_ text: String, problem: Bool = false, lasts: TimeInterval? = nil) { speak(text, problem: problem, lasts: lasts, step: nil) }

    /// 状态行平时那一句（Sift：索引状态）。正说着话时只记下，话说完（过了 lasts、清掉、那一步撤了）回到它。
    func rest(_ text: String, problem: Bool = false) {
        resting = (text, problem)
        if !speaking { apply(text, problem: problem, step: nil) }
    }

    /// 换了文件夹、换了页：说的话和「撤销」收掉，回到平时那一句（⌘Z 照样能撤）。
    func clear() {
        token += 1; speaking = false
        apply(resting.text, problem: resting.problem, step: nil)
    }

    /// 「撤销」按钮。
    @objc func undo() { step?.undoNow() }

    /// 窗口、视图跟着变（`UndoNoticeBar` 用它）。SwiftUI 读 @Published 就够。
    func watch(_ watcher: @escaping @MainActor (UndoNotice) -> Void) { watchers.append(watcher); watcher(self) }

    /// 只在离屏自检里用：每项开头清空撤销管理器（撤销、重做两边，连还开着的那一组），这一项登记的步骤自成一组。
    /// 真用时 AppKit 每个事件结束自己关组；离屏整套自检从头到尾不结束事件，前面几项的步骤和这一项的混进同一组，⌘Z 一下撤好几项。
    /// 不手动 endUndoGrouping()：关的是 AppKit 自动开的组，下一次登记会崩（同步）或卡死（Swift 任务里），2026-11-28 实测。
    /// 返回清之前有没有开着的组。
    @discardableResult
    static func clearForSelfTest(_ manager: UndoManager?) -> Bool {
        guard let manager else { return false }
        let wasOpen = manager.groupingLevel > 0
        manager.removeAllActions()
        return wasOpen
    }

    private func speak(_ text: String, problem: Bool, lasts: TimeInterval?, step: UndoNoticeStep?) {
        token += 1; speaking = true
        apply(text, problem: problem, step: step)
        guard let lasts else { return }
        let mine = token
        schedule(lasts) { [weak self] in
            guard let self, self.token == mine else { return }
            self.clear()
        }
    }

    private func stepRan(_ ran: UndoNoticeStep) {
        guard ran === step else { return }   // 早先那一步被 ⌘Z 撤了：现在说的话不动
        clear()
    }

    private func apply(_ text: String, problem: Bool, step: UndoNoticeStep?) {
        self.step = step
        if self.text != text { self.text = text }
        if self.problem != problem { self.problem = problem }
        let can = step.map { !$0.done } ?? false
        if canUndo != can { canUndo = can }
        for watcher in watchers { watcher(self) }
    }
}

/// AppKit 状态栏的一行：说的话（有问题红字、悬停看全文）+ 「撤销」（链接样式，不抢键盘）。
/// 要和产品自己的进度、按钮排在一起：把 `label`、`button` 拿去放进自己的那一排（它们就不在这一行里了）。
@MainActor final class UndoNoticeBar: NSStackView {
    let notice: UndoNotice
    let label = NSTextField(labelWithString: "")
    let button = NSButton(title: UndoNoticeText.undo, target: nil, action: nil)

    init(notice: UndoNotice) {
        self.notice = notice
        super.init(frame: .zero)
        orientation = .horizontal; spacing = 8; alignment = .centerY
        label.font = .systemFont(ofSize: 11); label.lineBreakMode = .byTruncatingMiddle
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        label.setAccessibilityIdentifier("undoNotice.text")
        button.isBordered = false; button.contentTintColor = .linkColor; button.font = .systemFont(ofSize: 11, weight: .semibold)
        button.controlSize = .small; button.refusesFirstResponder = true
        button.target = notice; button.action = #selector(UndoNotice.undo)
        button.setAccessibilityIdentifier("undoNotice.undo")
        addArrangedSubview(label); addArrangedSubview(button)
        notice.watch { [weak self] in self?.render($0) }
    }
    required init?(coder: NSCoder) { fatalError("UndoNoticeBar is built in code") }

    private func render(_ notice: UndoNotice) {
        label.stringValue = notice.text
        label.toolTip = notice.text.isEmpty ? nil : notice.text
        label.textColor = notice.problem ? .systemRed : .secondaryLabelColor
        button.title = UndoNoticeText.undo
        button.isHidden = !notice.canUndo
    }
}

/// SwiftUI 的一行：`UndoNoticeLine(notice: notice)`。
struct UndoNoticeLine: View {
    @ObservedObject var notice: UndoNotice
    var body: some View {
        HStack(spacing: 8) {
            SwiftUI.Text(notice.text).font(.system(size: 11.5)).foregroundStyle(notice.problem ? SwiftUI.Color.red : SwiftUI.Color.secondary)
                .lineLimit(1).truncationMode(.middle).help(notice.text).accessibilityIdentifier("undoNotice.text")
            if notice.canUndo {
                SwiftUI.Button(UndoNoticeText.undo) { notice.undo() }.buttonStyle(.link).font(.system(size: 11.5, weight: .semibold))
                    .accessibilityIdentifier("undoNotice.undo")
            }
        }
    }
}

// MARK: - 自检

extension UndoNotice {
    /// 产品 `--self-test` 里并入：自己的撤销管理器（不碰窗口、不弹东西），把 Sift、Lumen 遇到过的几种情形各走一遍。
    @MainActor static func selfTest() -> [String: Bool] {
        var checks: [String: Bool] = [:]
        final class Tally: NSObject { var n = 0; @objc func fire(_ sender: Any?) { n += 1 } }
        func closed() -> UndoManager { let m = UndoManager(); m.groupsByEvent = false; return m }
        func other(_ m: UndoManager, _ name: String, _ t: Tally) {   // 别的代码登记的一步（另一组）
            let own = !m.groupsByEvent && m.groupingLevel == 0
            if own { m.beginUndoGrouping() }
            m.registerUndo(withTarget: t, selector: #selector(Tally.fire(_:)), object: t); m.setActionName(name)
            if own { m.endUndoGrouping() }
        }
        var timers: [@MainActor () -> Void] = []

        // 1. 登记、说话、「撤销」出现；在栈顶时「撤销」就是 ⌘Z（重做也照 ⌘Z）、只办一次
        do {
            let m = closed(), notice = UndoNotice(undoManager: { m }), redo = Tally()
            var ran = 0
            notice.rest("平时")
            let step = notice.offer("已移出 2 项 · ⌘Z 撤销", name: "移出") {
                ran += 1
                if m.isUndoing { m.registerUndo(withTarget: redo, selector: #selector(Tally.fire(_:)), object: redo) }   // 能重做的那种：撤的时候登记重做
            }
            checks["undoNotice.offerRegisters"] = m.canUndo && m.undoActionName == "移出" && notice.canUndo && notice.text.contains("2")
            let top = notice.step?.onTop == true
            notice.undo()
            checks["undoNotice.buttonIsUndoOnTop"] = top && ran == 1 && !m.canUndo && m.canRedo && !notice.canUndo && notice.text == "平时"
            notice.undo(); m.removeAllActions()
            step.fire(nil); step.run(); step.undoNow()   // 被摘漏了、同组被 ⌘Z 带着再撤一次、产品自己又调一次：都不再办
            checks["undoNotice.runsOnce"] = ran == 1 && step.done
        }
        // 2. 不在栈顶（后来又登记了别的一步）：摘掉这一步再办；⌘Z 撤的是后来那步，不会再办这一步
        do {
            let m = closed(), notice = UndoNotice(undoManager: { m }), later = Tally()
            var ran = 0
            notice.offer("已隐藏 1 项", name: "隐藏") { ran += 1 }
            other(m, "改名", later)
            let top = notice.step?.onTop == true
            notice.undo()
            let after = ran == 1 && later.n == 0 && m.canUndo && m.undoActionName == "改名"
            m.undo()
            checks["undoNotice.buttonOffTopRemoves"] = !top && after && later.n == 1 && ran == 1 && !m.canUndo
        }
        // 3. 同名的后来又登记了几步（另一句话经这里登记的那步、别的代码登记的那步）：先前那句的「撤销」不当成栈顶去 undo()。
        //    认不出的边界：不经这里、用同一个名字登记、正压在“最后经这里登记的那一步”上面的，按名字分不出来（README 有写）。
        do {
            let m = closed(), notice = UndoNotice(undoManager: { m }), sameName = Tally()
            var ran = 0
            notice.offer("已移到废纸篓 1 项", name: "移到废纸篓") { ran += 1 }
            let first = notice.step
            let second = UndoNotice(undoManager: { m })
            second.offer("已移到废纸篓 1 项", name: "移到废纸篓") {}
            other(m, "移到废纸篓", sameName)
            let top = first?.onTop == true
            notice.undo()
            checks["undoNotice.sameNameNotMistaken"] = !top && ran == 1 && sameName.n == 0 && m.undoActionName == "移到废纸篓"
        }
        // 4. 组还开着（离屏自检不结束事件，前面一项的步骤在同一组里）：「撤销」不调 undo()，只办这一步；前面那步留在 ⌘Z 上，这一步不再办。
        //    一份是窗口那样自动开的组（groupsByEvent，登记时自己开、不结束事件就一直开着；最后由 undo() 自己关上），一份是产品自己开着的组。
        do {
            let auto = UndoManager(), earlier = Tally()
            other(auto, "前一项", earlier)
            let notice = UndoNotice(undoManager: { auto })
            var ran = 0
            notice.offer("已隐藏 2 页", name: "隐藏") { ran += 1 }
            let open = auto.groupingLevel == 1 && notice.step?.onTop == false
            notice.undo()
            let only = ran == 1 && earlier.n == 0
            auto.undo()
            let autoOK = open && only && earlier.n == 1 && ran == 1 && !auto.canUndo && auto.groupingLevel == 0

            let held = closed(), before = Tally()
            held.beginUndoGrouping()
            other(held, "前一项", before)
            let mine = UndoNotice(undoManager: { held })
            var done = 0
            mine.offer("已归档 1 项", name: "归档") { done += 1 }
            mine.undo()
            let onlyMine = done == 1 && before.n == 0
            held.endUndoGrouping()
            held.undo()
            checks["undoNotice.openGroupNotMixed"] = autoOK && onlyMine && before.n == 1 && done == 1 && !held.canUndo
        }
        // 5. clearForSelfTest：每项开头清空（连开着的组），这一项的步骤自成一组，⌘Z 只撤这一项、不带上前面几项的
        do {
            let m = UndoManager(), earlier = Tally()
            other(m, "前一项", earlier)
            let wasOpen = UndoNotice.clearForSelfTest(m)
            let empty = !m.canUndo && m.groupingLevel == 0
            let notice = UndoNotice(undoManager: { m })
            var first = 0, second = 0
            notice.offer("已归档 1 项", name: "归档") { first += 1 }
            m.undo()
            let one = first == 1 && earlier.n == 0 && !m.canUndo
            UndoNotice.clearForSelfTest(m)
            notice.offer("已归档 2 项", name: "归档") { second += 1 }
            m.undo()
            checks["undoNotice.clearForSelfTestSeparates"] = wasOpen && empty && one && second == 1 && first == 1 && earlier.n == 0 && !m.canUndo
                && !UndoNotice.clearForSelfTest(nil)
        }
        // 6. ⌘Z（菜单）撤的：「撤销」收起、回到平时那句，再点「撤销」不再办
        do {
            let m = closed(), notice = UndoNotice(undoManager: { m })
            var ran = 0
            notice.rest("已索引 3 个文件")
            notice.offer("已移到废纸篓 1 项 · ⌘Z 放回", name: "移到废纸篓") { ran += 1; notice.say(UndoNoticeText.restored(1)) }
            m.undo()
            let said = notice.text == UndoNoticeText.restored(1) && !notice.canUndo
            notice.undo()
            checks["undoNotice.commandZPath"] = ran == 1 && said && !m.canUndo
        }
        // 7. 说了别的：「撤销」收起，⌘Z 照样能撤、撤了不动现在说的话（Lumen）
        do {
            let m = closed(), notice = UndoNotice(undoManager: { m })
            var ran = 0
            notice.offer("已隐藏 2 页 · ⌘Z 放回", name: "隐藏") { ran += 1 }
            notice.say("正在索引…")
            let hidden = !notice.canUndo && notice.step == nil && notice.text == "正在索引…" && m.canUndo && m.undoActionName == "隐藏"
            m.undo()
            checks["undoNotice.sayHidesButKeepsUndo"] = hidden && ran == 1 && notice.text == "正在索引…"
        }
        // 8. 只留几秒（Sift 搜索窗）：说着话时改平时那句不打断；到点回到平时那句；有问题是红字；过时的计时不收新的话
        do {
            let m = closed(), notice = UndoNotice(undoManager: { m })
            notice.schedule = { _, run in timers.append(run) }
            notice.rest("平时")
            notice.offer("已移到废纸篓 1 项；1 项没办成：原处已有同名文件", name: "移到废纸篓", problem: true, lasts: 30) {}
            notice.rest("平时 2")
            let holding = notice.text.contains("没办成") && notice.problem && notice.canUndo
            let stale = timers.count
            notice.offer("已移到废纸篓 2 项", name: "移到废纸篓", lasts: 8) {}
            if stale >= 1 { timers[stale - 1]() }       // 前一句的计时到点：新的话不收
            let kept = notice.text == "已移到废纸篓 2 项" && notice.canUndo && !notice.problem
            timers.last?()
            checks["undoNotice.lastsThenRests"] = holding && kept && notice.text == "平时 2" && !notice.canUndo && !notice.problem && m.canUndo
        }
        // 9. 新的话顶掉旧的：「撤销」只管新的那一步；旧的那步照样在 ⌘Z 上
        do {
            let m = closed(), notice = UndoNotice(undoManager: { m })
            var old = 0, new = 0
            notice.offer("旧", name: "隐藏") { old += 1 }
            notice.offer("新", name: "隐藏") { new += 1 }
            notice.undo()
            let firstNew = new == 1 && old == 0
            m.undo()
            checks["undoNotice.newerReplaces"] = firstNew && old == 1 && new == 1 && !m.canUndo
        }
        // 10. 没有撤销管理器：「撤销」照样办、只办一次；clear 收掉
        do {
            let notice = UndoNotice()
            var ran = 0
            notice.offer("已移出 1 项", name: "移出") { ran += 1 }
            let shown = notice.canUndo
            notice.undo(); notice.undo()
            notice.offer("已移出 1 项", name: "移出") { ran += 10 }
            notice.clear()
            checks["undoNotice.noManager"] = shown && ran == 1 && !notice.canUndo && notice.text.isEmpty
        }
        // 11. AppKit 那一行：字、红字、「撤销」出不出、点了就是 notice.undo()
        do {
            let m = closed(), notice = UndoNotice(undoManager: { m }), bar = UndoNoticeBar(notice: notice)
            var ran = 0
            notice.offer("已移到废纸篓 1 项；1 项没办成", name: "移到废纸篓", problem: true) { ran += 1 }
            let shown = bar.label.stringValue == notice.text && !bar.button.isHidden && bar.label.textColor == .systemRed
                && bar.label.toolTip == notice.text && bar.button.refusesFirstResponder
            if let action = bar.button.action { _ = (bar.button.target as? NSObject)?.perform(action, with: bar.button) }
            checks["undoNotice.barRenders"] = shown && ran == 1 && bar.button.isHidden && bar.label.stringValue.isEmpty && !m.canUndo
                && bar.button.accessibilityIdentifier() == "undoNotice.undo" && bar.arrangedSubviews.count == 2
        }
        // 12. 文字自带中英（网页桥 files.js 同一句）
        do {
            let keep = UndoNoticeText.chinese
            UndoNoticeText.chinese = { true }
            let zh = UndoNoticeText.done(3) == "已移出 3 项 · ⌘Z 撤销" && UndoNoticeText.done(2, verb: "隐藏", undoable: false) == "已隐藏 2 项"
                && UndoNoticeText.restored(2) == "已恢复 2 项" && UndoNoticeText.undo == "撤销"
            UndoNoticeText.chinese = { false }
            let en = UndoNoticeText.done(3) == "Removed 3 · ⌘Z to undo" && UndoNoticeText.restored(2) == "Restored 2" && UndoNoticeText.undo == "Undo"
                && UndoNoticeText.failed(1, "busy") == "1 failed: busy"
            UndoNoticeText.chinese = keep
            checks["undoNotice.text"] = zh && en
        }
        return checks
    }
}
