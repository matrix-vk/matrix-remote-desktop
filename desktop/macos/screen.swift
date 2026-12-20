import AppKit
import ApplicationServices
import ScreenCaptureKit

private let screenWidth = 640
private let screenHeight = 360
private let frameBytes = screenWidth * screenHeight * 4

@MainActor
private struct PrimaryDisplay {
    let id: CGDirectDisplayID
    let bounds: CGRect
    let picture: CGRect
    let configuration: SCStreamConfiguration
    let filter: SCContentFilter

    init() async throws {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        let id = CGMainDisplayID()
        let bounds = CGDisplayBounds(id)
        guard let display = content.displays.first(where: { $0.displayID == id }),
              bounds.width > 0, bounds.height > 0 else { throw CocoaError(.featureUnsupported) }
        let scale = min(CGFloat(screenWidth) / bounds.width, CGFloat(screenHeight) / bounds.height)
        let width = max(1, Int((bounds.width * scale).rounded()))
        let height = max(1, Int((bounds.height * scale).rounded()))
        self.id = id
        self.bounds = bounds
        picture = CGRect(x: (screenWidth - width) / 2, y: (screenHeight - height) / 2, width: width, height: height)
        configuration = SCStreamConfiguration()
        configuration.width = width
        configuration.height = height
        configuration.showsCursor = true
        filter = SCContentFilter(display: display, excludingWindows: [])
    }

    var isAvailable: Bool {
        CGPreflightScreenCaptureAccess() && CGMainDisplayID() == id && CGDisplayBounds(id) == bounds
    }

    func frame() async throws -> Data {
        guard isAvailable else { throw CocoaError(.featureUnsupported) }
        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: configuration)
        var frame = Data(count: frameBytes)
        try frame.withUnsafeMutableBytes { (pixels: UnsafeMutableRawBufferPointer) in
            let flags = CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue).union(.byteOrder32Little)
            guard let context = CGContext(data: pixels.baseAddress, width: screenWidth, height: screenHeight,
                                          bitsPerComponent: 8, bytesPerRow: screenWidth * 4,
                                          space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: flags.rawValue) else {
                throw CocoaError(.featureUnsupported)
            }
            let destination = CGRect(x: picture.minX, y: CGFloat(screenHeight) - picture.maxY, width: picture.width, height: picture.height)
            context.draw(image, in: destination)
        }
        return frame
    }
}

@MainActor
func nativeScreenCapabilities() async -> [String: Bool] {
    let permission = CGPreflightScreenCaptureAccess()
    var captured = false
    if permission, let display = try? await PrimaryDisplay(), let frame = try? await display.frame() {
        captured = stride(from: 0, to: frame.count, by: 4).contains {
            frame[$0] != 0 || frame[$0 + 1] != 0 || frame[$0 + 2] != 0
        }
    }
    return ["screen_recording": permission, "accessibility": AXIsProcessTrusted(), "captured_nonblack_frame": captured]
}

struct ScreenInputEvent: Codable {
    let kind: Int
    let x: UInt32
    let y: UInt32
    let character: UInt32
}

struct ControlTarget {
    let pid: pid_t
    let window: CGWindowID

    static func frontmost() -> ControlTarget? {
        guard let app = NSWorkspace.shared.frontmostApplication, app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
              let windows = visibleWindows(),
              let item = windows.first(where: {
                  ($0[kCGWindowOwnerPID as String] as? NSNumber)?.int32Value == app.processIdentifier
                    && ($0[kCGWindowLayer as String] as? NSNumber)?.intValue == 0
              }),
              let window = (item[kCGWindowNumber as String] as? NSNumber)?.uint32Value else { return nil }
        return ControlTarget(pid: app.processIdentifier, window: window)
    }

    private static func visibleWindows() -> [[String: Any]]? {
        CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID) as? [[String: Any]]
    }

    func apply(_ input: ScreenInputEvent, display: CGDirectDisplayID, rectangle: CGRect) {
        guard AXIsProcessTrusted(), NSWorkspace.shared.frontmostApplication?.processIdentifier == pid,
              let windows = Self.visibleWindows(),
              windows.first(where: { ($0[kCGWindowLayer as String] as? NSNumber)?.intValue == 0 })
              .flatMap({ ($0[kCGWindowNumber as String] as? NSNumber)?.uint32Value }) == window
        else { return }
        let flags = CGEventSource.flagsState(.combinedSessionState)
        guard flags.intersection([.maskCommand, .maskControl, .maskAlternate]).isEmpty else { return }

        if input.kind == 3, let scalar = UnicodeScalar(input.character) {
            let key: CGKeyCode = scalar.value == 10 ? 36 : scalar.value == 8 ? 51 : 0
            let units = Array(String(scalar).utf16)
            for down in [true, false] {
                guard let event = CGEvent(keyboardEventSource: nil, virtualKey: key, keyDown: down) else { return }
                if key == 0 { event.keyboardSetUnicodeString(stringLength: units.count, unicodeString: units) }
                event.postToPid(pid)
            }
            return
        }

        let position = CGPoint(x: CGFloat(input.x), y: CGFloat(input.y))
        guard rectangle.contains(position) else { return }
        let area = CGDisplayBounds(display)
        let absolute = CGPoint(
            x: area.minX + (position.x - rectangle.minX) * area.width / rectangle.width,
            y: area.minY + (position.y - rectangle.minY) * area.height / rectangle.height
        )
        let hovered = windows.first {
            guard let values = $0[kCGWindowBounds as String] as? [String: Any],
                  let bounds = CGRect(dictionaryRepresentation: values as CFDictionary) else { return false }
            return bounds.contains(absolute)
        }
        guard (hovered?[kCGWindowNumber as String] as? NSNumber)?.uint32Value == window else { return }
        let actions: [CGEventType] = input.kind == 2 ? [.mouseMoved, .leftMouseDown, .leftMouseUp] : [.mouseMoved]
        for kind in actions {
            CGEvent(mouseEventSource: nil, mouseType: kind, mouseCursorPosition: absolute, mouseButton: .left)?.postToPid(pid)
        }
    }
}

@MainActor
private final class ScreenView: NSView {
    var image: CGImage? { didSet { needsDisplay = true } }
    var send: ((ScreenInputEvent) -> Void)?
    private var lastMotion = Date.distantPast
    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.black.setFill()
        bounds.fill()
        guard let image else { return }
        NSImage(cgImage: image, size: bounds.size).draw(
            in: bounds, from: .zero, operation: .copy, fraction: 1, respectFlipped: true, hints: nil
        )
    }

    override func mouseMoved(with event: NSEvent) {
        guard Date().timeIntervalSince(lastMotion) >= 0.05 else { return }
        lastMotion = Date()
        pointer(event, kind: 1)
    }

    override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
        pointer(event, kind: 2)
    }

    private func pointer(_ event: NSEvent, kind: Int) {
        guard window?.isKeyWindow == true, image != nil else { return }
        let point = convert(event.locationInWindow, from: nil)
        guard bounds.contains(point) else { return }
        send?(ScreenInputEvent(kind: kind, x: UInt32(point.x * CGFloat(screenWidth) / bounds.width),
                              y: UInt32(point.y * CGFloat(screenHeight) / bounds.height), character: 0))
    }

    override func keyDown(with event: NSEvent) {
        if event.keyCode == 53 { window?.performClose(nil); return }
        guard window?.isKeyWindow == true, image != nil,
              event.modifierFlags.intersection([.command, .control, .option]).isEmpty else { return }
        let character = event.keyCode == 36 ? UInt32(10) : event.keyCode == 51 ? UInt32(8) : event.characters?.unicodeScalars.first?.value
        if let character { send?(ScreenInputEvent(kind: 3, x: 0, y: 0, character: character)) }
    }
}

@MainActor
final class NativeScreen: NSObject, NSWindowDelegate {
    private let worker = Process()
    private let input = Pipe()
    private let output = Pipe()
    private let host: Bool
    private let control: Bool
    private let target: ControlTarget?
    private var buffer = Data()
    private var capture: Task<Void, Never>?
    private var view: ScreenView?
    private var window: NSWindow?
    private var displayID: CGDirectDisplayID?
    private var picture = CGRect.zero
    private var displayBounds = CGRect.zero
    private let writes = DispatchQueue(label: "org.matrixremotedesktop.screen-writes")
    private var writePending = false
    private var lifecycleObservers: [NSObjectProtocol] = []
    private var stopped = false
    var onStop: (() -> Void)?

    init(executable: URL, binding: Data, ticket: String, sender: Bool, control: Bool, target: ControlTarget?) throws {
        self.host = sender
        self.control = control
        self.target = target
        super.init()
        let config: [String: Any] = [
            "binding": try JSONSerialization.jsonObject(with: binding), "ticket": ticket,
            "sender": sender, "control": control,
        ]
        let header = try JSONSerialization.data(withJSONObject: config)
        worker.executableURL = executable
        worker.arguments = ["--screen-worker"]
        worker.standardInput = input
        worker.standardOutput = output
        output.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let data = handle.availableData
            if data.isEmpty { handle.readabilityHandler = nil }
            DispatchQueue.main.async { self?.read(data) }
        }
        do {
            try worker.run()
            try input.fileHandleForWriting.write(contentsOf: header + Data([10]))
        } catch {
            output.fileHandleForReading.readabilityHandler = nil
            if worker.isRunning { worker.terminate() }
            throw error
        }
        let manager = NSWorkspace.shared.notificationCenter
        for notification in [NSWorkspace.willSleepNotification, NSWorkspace.screensDidSleepNotification, NSWorkspace.sessionDidResignActiveNotification] {
            lifecycleObservers.append(manager.addObserver(forName: notification, object: nil, queue: .main) { [weak self] _ in
                DispatchQueue.main.async { self?.stop() }
            })
        }
    }

    private func read(_ data: Data) {
        guard !stopped else { return }
        if data.isEmpty { stop(); return }
        buffer.append(data)
        while buffer.count >= 4 {
            let size = buffer.prefix(4).enumerated().reduce(0) { $0 + (Int($1.element) << ($1.offset * 8)) }
            guard size <= frameBytes else { stop(); return }
            guard buffer.count >= size + 4 else { return }
            let payload = Data(buffer.dropFirst(4).prefix(size))
            buffer = Data(buffer.dropFirst(size + 4))
            if size == 0 {
                if host { capture = Task { await self.share() } } else { show() }
            } else if host {
                if control, let id = displayID, CGMainDisplayID() == id, CGDisplayBounds(id) == displayBounds,
                   CGPreflightScreenCaptureAccess(),
                   let event = try? JSONDecoder().decode(ScreenInputEvent.self, from: payload) {
                    target?.apply(event, display: id, rectangle: picture)
                }
            } else if size == frameBytes {
                let flags = CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue).union(.byteOrder32Little)
                if let provider = CGDataProvider(data: payload as CFData) {
                    view?.image = CGImage(width: screenWidth, height: screenHeight, bitsPerComponent: 8, bitsPerPixel: 32,
                                          bytesPerRow: screenWidth * 4, space: CGColorSpaceCreateDeviceRGB(),
                                          bitmapInfo: flags, provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent)
                }
            }
        }
    }

    private func write(_ data: Data) {
        guard !stopped && !writePending else { return }
        var count = UInt32(data.count).littleEndian
        var packet = withUnsafeBytes(of: &count) { Data($0) }
        packet.append(data)
        let payload = packet
        let handle = input.fileHandleForWriting
        writePending = true
        writes.async { [weak self] in
            let success = (try? handle.write(contentsOf: payload)) != nil
            DispatchQueue.main.async {
                guard let self else { return }
                self.writePending = false
                if !success { self.stop() }
            }
        }
    }

    private func show() {
        let frame = NSRect(x: 0, y: 0, width: screenWidth, height: screenHeight)
        let view = ScreenView(frame: frame)
        if control {
            view.send = { [weak self] event in
                if let bytes = try? JSONEncoder().encode(event) { self?.write(bytes) }
            }
        }
        let window = NSWindow(contentRect: frame, styleMask: [.titled, .closable, .miniaturizable], backing: .buffered, defer: false)
        window.contentView = view
        window.acceptsMouseMovedEvents = true
        window.title = control ? "Matrix Remote Desktop · 远程控制" : "Matrix Remote Desktop · 仅查看"
        window.delegate = self
        window.isReleasedWhenClosed = false
        window.center()
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(view)
        self.view = view
        self.window = window
    }

    private func share() async {
        do {
            let display = try await PrimaryDisplay()
            displayID = display.id
            displayBounds = display.bounds
            picture = display.picture
            while !Task.isCancelled && !stopped {
                let frame = try await display.frame()
                guard !Task.isCancelled && !stopped else { break }
                write(frame)
                try await Task.sleep(for: .milliseconds(145))
            }
        } catch {
            // The control channel remains responsible for reporting that sharing ended.
        }
        stop()
    }

    func stop() {
        guard !stopped else { return }
        stopped = true
        capture?.cancel()
        output.fileHandleForReading.readabilityHandler = nil
        if worker.isRunning { worker.terminate() }
        let handle = input.fileHandleForWriting
        writes.async { try? handle.close() }
        for observer in lifecycleObservers { NSWorkspace.shared.notificationCenter.removeObserver(observer) }
        window?.delegate = nil
        window?.close()
        onStop?()
    }

    func windowWillClose(_ notification: Notification) { stop() }
}
