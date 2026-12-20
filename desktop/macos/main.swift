import AppKit
import UniformTypeIdentifiers

private let documentType = UTType(exportedAs: "org.matrixremotedesktop.connection")

private struct Document: Decodable {
    let instance_id: UUID
}

private final class ConnectionWindow: NSWindowController, NSWindowDelegate {
    private let status = NSTextField(wrappingLabelWithString: "正在连接实例…")
    private var child: Process?
    var onClose: (() -> Void)?

    init(openTarget: AnyObject, openAction: Selector) {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 490, height: 180),
            styleMask: [.titled, .closable, .miniaturizable],
            backing: .buffered, defer: false
        )
        super.init(window: window)
        window.title = "Matrix Remote Desktop"
        window.delegate = self
        window.center()

        let open = NSButton(title: "打开连接文档…", target: openTarget, action: openAction)
        let content = NSStackView(views: [status, open])
        content.orientation = .vertical
        content.alignment = .leading
        content.spacing = 16
        content.edgeInsets = NSEdgeInsets(top: 22, left: 22, bottom: 22, right: 22)
        content.translatesAutoresizingMaskIntoConstraints = false
        if let body = window.contentView {
            body.addSubview(content)
            NSLayoutConstraint.activate([
                content.topAnchor.constraint(equalTo: body.topAnchor),
                content.leadingAnchor.constraint(equalTo: body.leadingAnchor),
                content.trailingAnchor.constraint(equalTo: body.trailingAnchor),
                status.widthAnchor.constraint(lessThanOrEqualToConstant: 440),
            ])
        }
    }

    required init?(coder: NSCoder) { return nil }

    func showInstruction() {
        status.stringValue = "双击下载包中的 Connect.mrdconnect，或在这里打开连接文档。"
    }

    func start(_ binding: Data) throws {
        guard child == nil else { return }
        guard let executables = Bundle.main.executableURL?.deletingLastPathComponent() else {
            throw CocoaError(.fileNoSuchFile)
        }
        status.stringValue = "正在连接实例…"
        let process = Process()
        let input = Pipe()
        let output = Pipe()
        process.executableURL = executables.appendingPathComponent("matrix-connect")
        process.arguments = ["--binding-stdin"]
        process.standardInput = input
        process.standardOutput = output
        process.standardError = output
        output.fileHandleForReading.readabilityHandler = { [weak self, weak process] handle in
            let data = handle.availableData
            if data.isEmpty {
                handle.readabilityHandler = nil
                DispatchQueue.main.async {
                    guard let self, let process, self.child === process else { return }
                    self.child = nil
                    if self.status.stringValue.hasPrefix("Connected to ") {
                        self.status.stringValue = "连接已结束。重新打开连接文档即可再试。"
                    }
                }
                return
            }
            let text = String(decoding: data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            DispatchQueue.main.async {
                guard let self, let process, self.child === process, !text.isEmpty else { return }
                self.status.stringValue = text
            }
        }

        try process.run()
        child = process
        do {
            try input.fileHandleForWriting.write(contentsOf: binding)
            try input.fileHandleForWriting.close()
        } catch {
            if process.isRunning { process.terminate() }
            throw error
        }
    }

    func windowWillClose(_ notification: Notification) {
        if let child, child.isRunning { child.terminate() }
        onClose?()
    }
}

private final class AppDelegate: NSObject, NSApplicationDelegate {
    private var connections: [UUID: ConnectionWindow] = [:]
    private var welcome: ConnectionWindow?

    func applicationDidFinishLaunching(_ notification: Notification) {
        if connections.isEmpty { showWelcome() }
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls { openDocument(url) }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        if !flag { showWelcome() }
        return true
    }

    func applicationWillTerminate(_ notification: Notification) {
        for connection in Array(connections.values) { connection.close() }
    }

    @objc private func chooseDocument(_ sender: Any?) {
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [documentType]
        panel.allowsMultipleSelection = true
        if panel.runModal() == .OK {
            for url in panel.urls { openDocument(url) }
        }
    }

    private func showWelcome() {
        let introductory = welcome ?? makeWindow()
        welcome = introductory
        introductory.showInstruction()
        introductory.showWindow(nil)
        NSApp.activate()
    }

    private func makeWindow() -> ConnectionWindow {
        ConnectionWindow(openTarget: self, openAction: #selector(chooseDocument(_:)))
    }

    private func openDocument(_ url: URL) {
        do {
            guard url.isFileURL, url.pathExtension.lowercased() == "mrdconnect",
                  try url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true else {
                throw CocoaError(.fileReadUnsupportedScheme)
            }
            let file = try FileHandle(forReadingFrom: url)
            defer { try? file.close() }
            let data = try file.read(upToCount: 4097) ?? Data()
            guard data.count <= 4096 else { throw CocoaError(.fileReadTooLarge) }
            let document = try JSONDecoder().decode(Document.self, from: data)
            let id = document.instance_id
            let connection = connections[id] ?? makeWindow()
            try connection.start(data)
            connections[id] = connection
            connection.onClose = { [weak self] in self?.connections.removeValue(forKey: id) }
            welcome?.close()
            welcome = nil
            connection.showWindow(nil)
            NSApp.activate()
        } catch {
            let alert = NSAlert()
            alert.messageText = "无法打开连接文档"
            alert.informativeText = "请重新下载专属客户端包，再打开包中的 Connect.mrdconnect。"
            alert.runModal()
        }
    }
}

let application = NSApplication.shared
private let delegate = AppDelegate()
application.setActivationPolicy(.regular)
application.delegate = delegate
let menu = NSMenu()
let applicationItem = NSMenuItem()
let applicationMenu = NSMenu()
applicationMenu.addItem(withTitle: "退出 Matrix Remote Desktop", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
applicationItem.submenu = applicationMenu
menu.addItem(applicationItem)
application.mainMenu = menu
application.run()
