import AppKit
import ApplicationServices
import UniformTypeIdentifiers

private let documentType = UTType(exportedAs: "org.matrixremotedesktop.connection")

private struct Document: Decodable {
    let instance_id: UUID
}

private struct AssistanceCommand: Encodable {
    let action: Int
    let code: String
    let password: String
    let request_id: String
}

private struct AssistanceEvent: Decodable {
    let status: Int
    let code: String
    let password: String
    let request_id: String
    let seconds_remaining: Int
    let screen_ticket: String
    let screen_sender: Bool
    let screen_control: Bool
}

private final class ConnectionWindow: NSWindowController, NSWindowDelegate {
    private let status = NSTextField(wrappingLabelWithString: "正在连接实例…")
    private let invitation = NSTextField(labelWithString: "")
    private let codeInput = NSTextField(string: "")
    private let passwordInput = NSSecureTextField(string: "")
    private lazy var issue = NSButton(title: "生成邀请码", target: self, action: #selector(createInvitation))
    private lazy var join = NSButton(title: "请求协助会话", target: self, action: #selector(joinInvitation))
    private lazy var approve = NSButton(title: "批准仅查看", target: self, action: #selector(approveViewing))
    private lazy var approveControl = NSButton(title: "批准控制指定窗口", target: self, action: #selector(approveControlling))
    private lazy var decline = NSButton(title: "拒绝", target: self, action: #selector(declineRequest))
    private lazy var end = NSButton(title: "取消或结束", target: self, action: #selector(endSession))
    private lazy var reveal = NSButton(checkboxWithTitle: "显示邀请口令", target: self, action: #selector(updateInvitation))
    private lazy var entry = NSStackView(views: [codeInput, passwordInput, join])
    private var child: Process?
    private var commandWriter: FileHandle?
    private var outputBuffer = Data()
    private var sentInvitation: AssistanceEvent?
    private var request = ""
    private var awaitingApproval = false
    private var bindingDocument: Data?
    private var controlTarget: ControlTarget?
    private var media: NativeScreen?
    var onClose: (() -> Void)?

    init(openTarget: AnyObject, openAction: Selector) {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 540, height: 300),
            styleMask: [.titled, .closable, .miniaturizable],
            backing: .buffered, defer: false
        )
        super.init(window: window)
        window.title = "Matrix Remote Desktop"
        window.delegate = self
        window.center()

        let open = NSButton(title: "打开连接文档…", target: openTarget, action: openAction)
        codeInput.placeholderString = "8 位邀请码"
        passwordInput.placeholderString = "8 位口令"
        codeInput.widthAnchor.constraint(equalToConstant: 122).isActive = true
        passwordInput.widthAnchor.constraint(equalToConstant: 122).isActive = true
        invitation.isSelectable = true
        let content = NSStackView(views: [
            status, open, NSStackView(views: [issue, reveal]), invitation, entry,
            NSStackView(views: [approve, approveControl, decline, end]),
        ])
        content.orientation = .vertical
        content.alignment = .leading
        content.spacing = 16
        content.edgeInsets = NSEdgeInsets(top: 22, left: 22, bottom: 22, right: 22)
        content.translatesAutoresizingMaskIntoConstraints = false
        showControls(connected: false)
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
        outputBuffer.removeAll()
        let process = Process()
        let input = Pipe()
        let output = Pipe()
        process.executableURL = executables.appendingPathComponent("matrix-connect")
        process.arguments = ["--assist-screen-stdin"]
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
                    try? self.commandWriter?.close()
                    self.commandWriter = nil
                    self.stopMedia()
                    self.showControls(connected: false)
                    if self.status.stringValue.hasPrefix("Connected to ") {
                        self.status.stringValue = "连接已结束。重新打开连接文档即可再试。"
                    }
                }
                return
            }
            DispatchQueue.main.async {
                guard let self, let process, self.child === process else { return }
                self.consumeOutput(data)
            }
        }

        try process.run()
        child = process
        do {
            var line = binding
            line.append(10)
            try input.fileHandleForWriting.write(contentsOf: line)
            commandWriter = input.fileHandleForWriting
            bindingDocument = binding
        } catch {
            if process.isRunning { process.terminate() }
            throw error
        }
    }

    private func consumeOutput(_ data: Data) {
        outputBuffer.append(data)
        while let end = outputBuffer.firstIndex(of: 10) {
            let text = String(decoding: outputBuffer[..<end], as: UTF8.self)
            outputBuffer.removeSubrange(...end)
            let prefix = "MATRIX_ASSISTANCE "
            if text == "MATRIX_ASSISTANCE_READY" {
                showControls(connected: true)
            } else if text.hasPrefix(prefix) {
                let payload = Data(text.dropFirst(prefix.count).utf8)
                if let event = try? JSONDecoder().decode(AssistanceEvent.self, from: payload) {
                    receive(event)
                }
            } else if !text.isEmpty {
                status.stringValue = text
            }
        }
        if outputBuffer.count > 65_536 { child?.terminate() }
    }

    private func showControls(connected: Bool) {
        issue.isHidden = !connected
        entry.isHidden = !connected
        issue.isEnabled = request.isEmpty
        join.isEnabled = request.isEmpty
        approve.isHidden = !connected || !awaitingApproval
        approveControl.isHidden = approve.isHidden
        decline.isHidden = approve.isHidden
        end.isHidden = !connected || (request.isEmpty && sentInvitation == nil)
        reveal.isHidden = !connected || sentInvitation == nil
        invitation.isHidden = reveal.isHidden
        if !connected {
            sentInvitation = nil
            request = ""
            awaitingApproval = false
            controlTarget = nil
            invitation.stringValue = ""
            passwordInput.stringValue = ""
        }
    }

    private func receive(_ event: AssistanceEvent) {
        switch event.status {
        case 1:
            sentInvitation = event
            reveal.state = .off
            updateInvitation()
            status.stringValue = "邀请码已生成，5 分钟内有效。"
        case 2, 3, 4, 5:
            sentInvitation = nil
            invitation.stringValue = ""
            request = event.request_id
            awaitingApproval = event.status == 3
            switch event.status {
            case 2: status.stringValue = "等待对方在本机确认。"
            case 3: status.stringValue = "有人请求协助。请先确认对方身份，再决定是否批准仅查看。"
            case 4:
                if event.screen_ticket.isEmpty {
                    status.stringValue = "此连接无法建立画面通道。"
                } else {
                    startMedia(event)
                }
            default:
                stopMedia()
                status.stringValue = "协助请求已结束。"
                request = ""
            }
        case 6: status.stringValue = "邀请码或口令不可用。"
        case 7: status.stringValue = "请先结束正在进行的协助请求。"
        default: return
        }
        showControls(connected: true)
    }

    private func send(_ action: Int, code: String = "", password: String = "") {
        guard let commandWriter else { return }
        do {
            let command = AssistanceCommand(action: action, code: code, password: password, request_id: request)
            var line = try JSONEncoder().encode(command)
            line.append(10)
            try commandWriter.write(contentsOf: line)
        } catch {
            status.stringValue = "连接已中断。"
            showControls(connected: false)
        }
    }

    @objc private func createInvitation() { send(1) }
    @objc private func joinInvitation() {
        let code = codeInput.stringValue
        let password = passwordInput.stringValue
        guard code.utf8.count == 8 && password.utf8.count == 8 else {
            status.stringValue = "请输入 8 位邀请码和 8 位口令。"
            return
        }
        passwordInput.stringValue = ""
        send(2, code: code, password: password)
    }
    @objc private func approveViewing() {
        guard checkCapturePermission() else { return }
        controlTarget = nil
        send(3)
    }
    @objc private func approveControlling() {
        guard checkCapturePermission() else { return }
        guard AXIsProcessTrusted() else {
            let options = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true]
            _ = AXIsProcessTrustedWithOptions(options as CFDictionary)
            status.stringValue = "请在系统设置授予辅助功能权限，再重新批准。"
            return
        }
        let expected = request
        status.stringValue = "请在四秒内切换到要授权控制的应用窗口。"
        DispatchQueue.main.asyncAfter(deadline: .now() + 4) { [weak self] in
            guard let self, self.request == expected, self.awaitingApproval else { return }
            guard let target = ControlTarget.frontmost() else {
                self.status.stringValue = "没有选中可授权的应用窗口。"
                return
            }
            self.controlTarget = target
            self.send(6)
        }
    }
    private func checkCapturePermission() -> Bool {
        if CGPreflightScreenCaptureAccess() { return true }
        _ = CGRequestScreenCaptureAccess()
        status.stringValue = "请授予屏幕录制权限，再重新批准。"
        return false
    }
    private func startMedia(_ event: AssistanceEvent) {
        guard let executable = Bundle.main.executableURL?.deletingLastPathComponent().appendingPathComponent("matrix-connect"),
              let bindingDocument else { return }
        let target = controlTarget
        stopMedia()
        do {
            let screen = try NativeScreen(executable: executable, binding: bindingDocument, ticket: event.screen_ticket,
                                          sender: event.screen_sender, control: event.screen_control, target: target)
            screen.onStop = { [weak self] in
                self?.status.stringValue = "画面通道已结束。"
                self?.send(5)
            }
            media = screen
            status.stringValue = event.screen_sender ? "正在共享主显示器。" : "正在连接远程画面。"
        } catch {
            status.stringValue = "无法启动画面通道。"
            send(5)
        }
    }
    private func stopMedia() {
        let current = media
        media = nil
        controlTarget = nil
        current?.onStop = nil
        current?.stop()
    }
    @objc private func declineRequest() { send(4) }
    @objc private func endSession() {
        stopMedia()
        send(5)
    }
    @objc private func updateInvitation() {
        guard let current = sentInvitation else { return }
        let password = reveal.state == .on ? current.password : "••••••••"
        invitation.stringValue = "邀请码 \(current.code)　口令 \(password)"
    }

    func windowWillClose(_ notification: Notification) {
        stopMedia()
        try? commandWriter?.close()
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
if CommandLine.arguments.dropFirst().elementsEqual(["--native-capabilities"]) {
    Task { @MainActor in
        let capabilities = await nativeScreenCapabilities()
        if let bytes = try? JSONEncoder().encode(capabilities) {
            print(String(decoding: bytes, as: UTF8.self))
        }
        exit(0)
    }
    application.run()
    exit(0)
}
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
