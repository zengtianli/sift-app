// Shared application support.
// 由 vendor-lifecycle.py --preview 分发到各产品；不要在产品里改副本）。
//
// 本人 2026-11-27：“例如clip 没有加上 苹果的直觉引用，例如 space就是预览，预览图片啥的”（~/Apps/docs/owner-standard.md 第 6 条）。
// 选中能看的东西按空格，弹出系统自己的快速查看面板（和访达同一个）；再按空格或 Esc 关；面板开着时方向键换下一条。
// 抽自 Sift 的结果列表（SearchWindowController 的 toggleQuickLook / QLPreviewPanel 数据源），Clip 第一个接。
//
// 用法（产品只给两样：现在要看哪些文件、面板开着时按键怎么办）：
//   // 列表或网格有焦点、按了空格：
//   QuickPreview.shared.toggle(in: window, items: { 选中的那几条.map { QuickPreview.Item(文件URL, title: 标题) } },
//                              current: { 光标所在那条在 items 里的下标 }, onKey: { event in 挪选择…; return 处理了没有 })
//   // 选择变了（方向键、点了别的行）：
//   QuickPreview.shared.refresh()
//   // 窗口藏起来、关掉：
//   QuickPreview.shared.close()
// 面板只认本机文件。文字、链接这类没有文件的，用 `scratchFile` 写一个临时文件（`textPage` / `cardPage` 出大字的 HTML），
// 面板关掉时这些临时文件一并清掉。产品 `--self-test` 里并入 `QuickPreview.selfTest()`。
// 不要在单款里再手写一份 QLPreviewPanel 的数据源和响应链。
import AppKit
import Quartz

final class QuickPreview: NSResponder {
    static let shared = QuickPreview()

    /// 面板里的一项：一个本机文件，标题栏显示 `title`（不给就用文件名）。
    final class Item: NSObject, QLPreviewItem {
        let url: URL
        let title: String?
        init(_ url: URL, title: String? = nil) { self.url = url; self.title = title }
        var previewItemURL: URL! { url }
        var previewItemTitle: String! { title ?? url.lastPathComponent }
    }

    private(set) var items: [Item] = []
    private var source: (() -> [Item])?
    private var current: (() -> Int)?
    private var onKey: ((NSEvent) -> Bool)?
    private weak var host: NSWindow?

    var isVisible: Bool { QLPreviewPanel.sharedPreviewPanelExists() && QLPreviewPanel.shared().isVisible }

    /// 开着就关；关着就按 `items` 打开（一项都没有就不开，返回 false）。`items` / `current` 在每次 `refresh()` 时重取。
    @discardableResult
    func toggle(in window: NSWindow?, items: @escaping () -> [Item], current: (() -> Int)? = nil,
                onKey: ((NSEvent) -> Bool)? = nil) -> Bool {
        if isVisible { close(); return false }
        Self.clearScratch()  // 上一回面板是被自己关掉的（Esc、关闭钮）就没经过 close()，临时页在这里清
        let now = items()
        guard !now.isEmpty, let window else { return false }
        source = items; self.current = current; self.onKey = onKey; self.items = now
        attach(to: window)
        let panel = QLPreviewPanel.shared()!
        panel.makeKeyAndOrderFront(nil)
        panel.reloadData()
        panel.currentPreviewItemIndex = startIndex
        return true
    }

    /// 选择变了：面板开着就换成新的那几项；没有可看的了就关掉。
    /// 还是原来那几个文件（后台结果更新、新到一页）就不重载：多选时翻到第几项留着，只刷新当前这项的内容。
    func refresh() {
        guard isVisible, let source else { return }
        let before = items.map(\.url)
        items = source()
        guard !items.isEmpty else { close(); return }
        let panel = QLPreviewPanel.shared()!
        if items.map(\.url) == before { panel.refreshCurrentPreviewItem(); return }
        panel.reloadData()
        panel.currentPreviewItemIndex = startIndex
    }

    /// 关面板并忘掉这一回（窗口藏起来、关掉时也调它，不然面板会跟着 App 藏起来、下次唤出又弹回旧文件）。
    func close() {
        if isVisible { QLPreviewPanel.shared().orderOut(nil) }
        items = []; source = nil; current = nil; onKey = nil
        Self.clearScratch()
    }

    private var startIndex: Int { min(max(current?() ?? 0, 0), max(items.count - 1, 0)) }

    // 面板从主窗口的响应链里找“谁来控制我”：把自己挂在窗口后面一环（窗口原来的下一环接在自己后面）。
    private func attach(to window: NSWindow) {
        if host === window, window.nextResponder === self { return }
        detach()
        nextResponder = window.nextResponder
        window.nextResponder = self
        host = window
    }

    private func detach() {
        if let host, host.nextResponder === self { host.nextResponder = nextResponder }
        host = nil
    }

    override func acceptsPreviewPanelControl(_ panel: QLPreviewPanel!) -> Bool { true }
    // 面板开着时钥匙窗口换成别的窗口（设置、另一个窗口、弹出的表单），系统先 end 再在回来时 begin：
    // end 不丢“要看什么”（面板还开着，临时页也还在用），begin 按现在的选择重取，回来时不是一个空面板。
    override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        panel.dataSource = self; panel.delegate = self
        guard let source else { return }
        items = source()
        panel.reloadData()
        panel.currentPreviewItemIndex = startIndex
    }
    override func endPreviewPanelControl(_ panel: QLPreviewPanel!) { panel.dataSource = nil; panel.delegate = nil }

    // MARK: - 没有文件的内容：临时文件

    static var scratchDirectory: URL {
        FileManager.default.temporaryDirectory.appendingPathComponent("QuickPreview-\(Bundle.main.bundleIdentifier ?? "app")", isDirectory: true)
    }

    /// 写一个给面板看的临时文件（面板关掉时清掉）。`name` 要带扩展名，面板按它选怎么显示（.html、.txt、.rtf、.png…）。
    static func scratchFile(named name: String, contents: Data) -> URL? {
        let dir = scratchDirectory
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let url = dir.appendingPathComponent(name.replacingOccurrences(of: "/", with: "-"))
        return (try? contents.write(to: url, options: .atomic)) == nil ? nil : url
    }

    static func clearScratch() { try? FileManager.default.removeItem(at: scratchDirectory) }

    static func escapeHTML(_ s: String) -> String {
        s.replacingOccurrences(of: "&", with: "&amp;").replacingOccurrences(of: "<", with: "&lt;")
            .replacingOccurrences(of: ">", with: "&gt;").replacingOccurrences(of: "\"", with: "&quot;")
    }

    private static func page(_ body: String, extraCSS: String = "") -> Data {
        Data("""
        <!doctype html><html><head><meta charset="utf-8"><meta name="color-scheme" content="light dark"><style>
        html,body{margin:0;background:Canvas;color:CanvasText;font-family:-apple-system,"PingFang SC",sans-serif}
        body{padding:28px 34px}\(extraCSS)</style></head><body>\(body)</body></html>
        """.utf8)
    }

    /// 一段文字的大字全文（照原样换行；`monospaced` 给代码）。
    static func textPage(_ text: String, monospaced: Bool = false) -> Data {
        page("<div class=\"t\">\(escapeHTML(text))</div>",
             extraCSS: ".t{white-space:pre-wrap;word-break:break-word;font-size:\(monospaced ? "15px" : "20px");line-height:1.55;\(monospaced ? "font-family:ui-monospace,Menlo,monospace" : "")}")
    }

    /// 一张卡片：大标题、一行副标题、一句提示（链接：页面标题、地址、“回车在浏览器打开”）；可选一块颜色。
    static func cardPage(title: String, subtitle: String, hint: String = "", swatch: String? = nil) -> Data {
        let block = swatch.map { "<div class=\"sw\" style=\"background:\(escapeHTML($0))\"></div>" } ?? ""
        return page("""
        <div class="c">\(block)<div class="h">\(escapeHTML(title))</div><div class="s">\(escapeHTML(subtitle))</div>\(hint.isEmpty ? "" : "<div class=\"n\">\(escapeHTML(hint))</div>")</div>
        """, extraCSS: """
        body{display:flex;align-items:center;justify-content:center;min-height:calc(100vh - 56px)}
        .c{max-width:640px;text-align:center}.h{font-size:26px;font-weight:700;margin-bottom:10px;word-break:break-word}
        .s{font:15px ui-monospace,Menlo,monospace;color:#0F766E;word-break:break-all}.n{margin-top:18px;font-size:13px;opacity:.6}
        .sw{width:220px;height:140px;border-radius:14px;margin:0 auto 18px;box-shadow:0 0 0 1px rgba(127,127,127,.3)}
        """)
    }

    // MARK: - 面板的数据源与按键

    /// 自检用：不弹面板，只装上数据源那一层。
    func load(_ items: [Item], current: Int = 0, onKey: ((NSEvent) -> Bool)? = nil) {
        self.items = items; self.source = { items }; self.current = { current }; self.onKey = onKey
    }

    /// 产品自检里并入：数据源、标题、按键转交、关掉就忘、临时文件与转义（不弹面板、不碰屏幕）。
    static func selfTest() -> [String: Bool] {
        var checks: [String: Bool] = [:]
        let probe = QuickPreview()
        let a = URL(fileURLWithPath: "/tmp/a.png"), b = URL(fileURLWithPath: "/tmp/b.txt")
        var forwarded = 0
        probe.load([Item(a, title: "图片 5×3"), Item(b)], current: 1, onKey: { _ in forwarded += 1; return true })
        checks["quickPreview.count"] = probe.numberOfPreviewItems(in: nil) == 2
        let first = probe.previewPanel(nil, previewItemAt: 0) as? Item, second = probe.previewPanel(nil, previewItemAt: 1) as? Item
        checks["quickPreview.items"] = first?.previewItemURL == a && second?.previewItemURL == b
        checks["quickPreview.title"] = first?.previewItemTitle == "图片 5×3" && second?.previewItemTitle == "b.txt"
        checks["quickPreview.start"] = probe.startIndex == 1
        let key = NSEvent.keyEvent(with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0, context: nil,
                                   characters: " ", charactersIgnoringModifiers: " ", isARepeat: false, keyCode: 49)
        checks["quickPreview.keys"] = key.map { probe.previewPanel(nil, handle: $0) } == true && forwarded == 1
        checks["quickPreview.emptyNoPanel"] = probe.toggle(in: nil, items: { [] }) == false
        probe.load([Item(a)], onKey: { _ in true })
        probe.close()
        checks["quickPreview.closeForgets"] = probe.numberOfPreviewItems(in: nil) == 0 && key.map { probe.previewPanel(nil, handle: $0) } == false
        let page = String(decoding: textPage("<script>x</script> & 中文"), as: UTF8.self)
        checks["quickPreview.escape"] = page.contains("&lt;script&gt;") && !page.contains("<script>") && page.contains("中文") && page.contains("20px")
        let card = String(decoding: cardPage(title: "标题\"", subtitle: "a.b/?c=<d>", hint: "回车打开", swatch: "#AABBCC"), as: UTF8.self)
        checks["quickPreview.card"] = card.contains("标题&quot;") && card.contains("&lt;d&gt;") && card.contains("#AABBCC")
        let file = scratchFile(named: "selftest/1.html", contents: Data("x".utf8))
        checks["quickPreview.scratch"] = file.map { FileManager.default.fileExists(atPath: $0.path) && $0.path.hasPrefix(scratchDirectory.path) } == true
        clearScratch()
        checks["quickPreview.scratchCleared"] = !FileManager.default.fileExists(atPath: scratchDirectory.path)
        return checks
    }
}

extension QuickPreview: QLPreviewPanelDataSource, QLPreviewPanelDelegate {
    func numberOfPreviewItems(in panel: QLPreviewPanel!) -> Int { items.count }

    func previewPanel(_ panel: QLPreviewPanel!, previewItemAt index: Int) -> QLPreviewItem! {
        items.indices.contains(index) ? items[index] : nil
    }

    /// 面板开着时的按键先交给产品（方向键挪选择、回车、删除）；产品不处理的（Esc、空格）由面板自己关。
    func previewPanel(_ panel: QLPreviewPanel!, handle event: NSEvent!) -> Bool {
        guard let event, event.type == .keyDown, let onKey else { return false }
        return onKey(event)
    }
}
