import AppKit
import ApplicationServices
import CoreGraphics
import CryptoKit
import Foundation

private enum DriverError: Error, CustomStringConvertible {
    case unsafeJob, permission, missingWindow, missingControl(String), action(String)
    var description: String {
        switch self {
        case .unsafeJob: "Unsafe or malformed QA job"
        case .permission: "OS_PERMISSION: Accessibility and posting events"
        case .missingWindow: "The launched QA window is unavailable"
        case .missingControl(let name): "Missing UI control: \(name)"
        case .action(let name): "AX action failed: \(name)"
        }
    }
}

private struct Job: Decodable {
    let token: String
    let bundle: String
    let executable: String
    let sha256: String
    let bundleID: String
}

private struct Request: Decodable {
    let seq: Int
    let token: String
    let op: String
    let label: String?
    let text: String?
}

private enum LaunchMode: Equatable {
    case finder, permissionProbe, job(String), selfTest
}

private func launchMode(_ arguments: [String]) throws -> LaunchMode {
    if arguments.isEmpty { return .finder }
    guard arguments.count == 1, let argument = arguments.first else { throw DriverError.unsafeJob }
    switch argument {
    case "--await-permission": return .permissionProbe
    case "--self-test": return .selfTest
    default:
        guard argument.hasPrefix("/") else { throw DriverError.unsafeJob }
        return .job(argument)
    }
}

private func testLaunchModes() throws {
    let cases: [([String], LaunchMode)] = [
        ([], .finder), (["--await-permission"], .permissionProbe),
        (["/qa/jobs/example/attempt-1"], .job("/qa/jobs/example/attempt-1"))
    ]
    for (arguments, expected) in cases {
        guard try launchMode(arguments) == expected else { throw DriverError.unsafeJob }
    }
    for invalid in [["--unknown"], ["attempt-1"], ["--await-permission", "/qa/job"]] {
        guard (try? launchMode(invalid)) == nil else { throw DriverError.unsafeJob }
    }
    print("QA Runner launch modes PASS")
}

private func trusted() -> [String: Bool] {
    [
        "accessibility": AXIsProcessTrusted(),
        "eventPosting": CGPreflightPostEventAccess()
    ]
}

private func writeJSON(_ value: [String: Any], at destination: URL) throws {
    let bytes = try JSONSerialization.data(withJSONObject: value, options: [.sortedKeys, .prettyPrinted])
    try bytes.write(to: destination, options: .atomic)
}

private func within(_ url: URL, _ parent: URL) -> Bool {
    url.resolvingSymlinksInPath().path.hasPrefix(parent.resolvingSymlinksInPath().path + "/")
}

private func digest(_ url: URL) throws -> String {
    SHA256.hash(data: try Data(contentsOf: url)).map { String(format: "%02x", $0) }.joined()
}

private func activeQAConsole() -> Bool {
    let console = try? FileManager.default.attributesOfItem(atPath: "/dev/console")
    let owner = console?[.ownerAccountID] as? NSNumber
    return getuid() != 0 && owner?.uint32Value == getuid() && NSUserName() == "kvalahqa"
        && CGSessionCopyCurrentDictionary() != nil
}

private func checkOwnedRoot(_ root: URL) throws {
    let token = root.appendingPathComponent(".kvalah-qa-root")
    let directory = try root.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
    let marker = try token.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey])
    guard directory.isDirectory == true, directory.isSymbolicLink == false,
          marker.isRegularFile == true, marker.isSymbolicLink == false else { throw DriverError.unsafeJob }
    let owner = try FileManager.default.attributesOfItem(atPath: root.path)[.ownerAccountID] as? NSNumber
    let value = try JSONSerialization.jsonObject(with: Data(contentsOf: token)) as? [String: Any]
    guard owner?.uint32Value == getuid(), value?["owner"] as? UInt32 == getuid(),
          value?["purpose"] as? String == "kvalah-macos-qa" else { throw DriverError.unsafeJob }
}

private func cachePermissions(at root: URL, request: Bool) throws -> Bool {
    guard let executable = Bundle.main.executableURL else { throw DriverError.unsafeJob }
    let binary = try digest(executable)
    if request && !AXIsProcessTrusted() {
        let option = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
        _ = AXIsProcessTrustedWithOptions(option)
    }
    let deadline = ProcessInfo.processInfo.systemUptime + (request ? 300 : 0)
    var requestedPosting = false
    repeat {
        guard activeQAConsole() else { throw DriverError.permission }
        let permissions = trusted()
        var receipt: [String: Any] = permissions
        receipt["binary_sha256"] = binary
        try writeJSON(receipt, at: root.appendingPathComponent("permissions.json"))
        if permissions.values.allSatisfy({ $0 }) { return true }
        if !request { return false }
        if permissions["accessibility"] == true && permissions["eventPosting"] == false && !requestedPosting {
            requestedPosting = true
            _ = CGRequestPostEventAccess()
        }
        RunLoop.current.run(until: Date().addingTimeInterval(1))
    } while ProcessInfo.processInfo.systemUptime < deadline
    return false
}

private func showRunnerStatus(at root: URL) throws {
    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    app.activate()
    let alert = NSAlert()
    alert.messageText = "Kvalah QA Runner"
    do { try checkOwnedRoot(root) }
    catch {
        alert.informativeText = "The local QA profile has not been prepared. Open the approved RC24 QA bootstrap."
        alert.addButton(withTitle: "Close")
        alert.runModal()
        throw error
    }
    let ready = try cachePermissions(at: root, request: false)
    alert.informativeText = ready
        ? "The local QA queue can use Accessibility and post input events."
        : "Allow Kvalah QA Runner in System Settings to run the local QA queue."
    alert.addButton(withTitle: ready ? "Resume QA Queue" : "Request Access")
    alert.addButton(withTitle: "Close")
    guard alert.runModal() == .alertFirstButtonReturn else { return }
    guard try cachePermissions(at: root, request: !ready) else { throw DriverError.permission }
    guard activeQAConsole() else { throw DriverError.permission }
    let launch = Process()
    launch.executableURL = URL(fileURLWithPath: "/bin/launchctl")
    launch.arguments = ["kickstart", "gui/\(getuid())/org.kvalah.qa.runner.queue"]
    try launch.run()
    launch.waitUntilExit()
    if launch.terminationStatus != 0 {
        let unavailable = NSAlert(error: DriverError.action("Aqua QA queue unavailable"))
        unavailable.runModal()
        throw DriverError.action("Aqua QA queue unavailable")
    }
}

private func attr(_ node: AXUIElement, _ name: String) -> CFTypeRef? {
    var value: CFTypeRef?
    return AXUIElementCopyAttributeValue(node, name as CFString, &value) == .success ? value : nil
}

private func strings(_ node: AXUIElement, _ attributes: [String]) -> [String] {
    attributes.compactMap { attr(node, $0) as? String }
}

private func role(_ node: AXUIElement) -> String? { attr(node, "AXRole") as? String }

private final class Driver {
    let directory: URL
    let spec: Job
    var target: NSRunningApplication?

    init(directory: URL, spec: Job) {
        self.directory = directory
        self.spec = spec
    }

    private func app() throws -> NSRunningApplication {
        guard let app = target, !app.isTerminated else { throw DriverError.missingWindow }
        return app
    }

    private func tree() throws -> [AXUIElement] {
        let root = AXUIElementCreateApplication(try app().processIdentifier)
        AXUIElementSetMessagingTimeout(root, 1)
        var nodes = [root]
        var cursor = 0
        while cursor < nodes.count && nodes.count < 1500 {
            let item = nodes[cursor]
            cursor += 1
            if let children = attr(item, "AXChildren") as? [AXUIElement] {
                nodes.append(contentsOf: children.prefix(1500 - nodes.count))
            }
        }
        return nodes
    }

    private func find(_ name: String, roles: Set<String>) throws -> AXUIElement {
        for node in try tree()
            where roles.contains(role(node) ?? "")
                && strings(node, ["AXTitle","AXDescription","AXLabel","AXHelp"]).contains(name) {
            return node
        }
        throw DriverError.missingControl(name)
    }

    private func composer() throws -> AXUIElement {
        try find("Сообщение", roles: ["AXTextArea", "AXTextField"])
    }

    private func foreground() throws -> NSRunningApplication {
        let candidate = try app()
        if NSWorkspace.shared.frontmostApplication?.processIdentifier != candidate.processIdentifier {
            _ = candidate.activate(options: [])
        }
        let deadline = Date().addingTimeInterval(3)
        while NSWorkspace.shared.frontmostApplication?.processIdentifier != candidate.processIdentifier && Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.06))
        }
        let console = try FileManager.default.attributesOfItem(atPath: "/dev/console")[.ownerAccountID] as? NSNumber
        guard console?.uint32Value == getuid(),
              NSWorkspace.shared.frontmostApplication?.processIdentifier == candidate.processIdentifier else {
            throw DriverError.action("verified QA foreground window")
        }
        return candidate
    }

    private func key(_ code: CGKeyCode, flags: CGEventFlags = [], text: [UInt16] = []) throws {
        let pid = try foreground().processIdentifier
        for down in [true, false] {
            guard let event = CGEvent(keyboardEventSource: nil, virtualKey: code, keyDown: down) else {
                throw DriverError.action("keyboard")
            }
            event.flags = flags
            if down && !text.isEmpty {
                text.withUnsafeBufferPointer {
                    event.keyboardSetUnicodeString(stringLength: $0.count, unicodeString: $0.baseAddress!)
                }
            }
            guard NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else {
                throw DriverError.action("QA app lost focus during key event")
            }
            // WKWebView owns its editable input in a WebContent process. The
            // WindowServer routes the physical shortcut to the focused view.
            event.post(tap: .cghidEventTap)
        }
    }

    private func enter(_ text: String) throws -> String {
        _ = try foreground()
        let node = try composer()
        guard (attr(node, "AXFocused") as? Bool) == true else {
            throw DriverError.action("focused Unicode input")
        }
        let board = NSPasteboard.general
        let items = board.pasteboardItems ?? []
        // Preserve simple QA clipboard text. Rich items stay untouched.
        let simple = items.isEmpty || (items.count == 1 && items[0].types == [.string])
        if simple {
            let previous = board.string(forType: .string)
            if (previous?.utf16.count ?? 0) <= 8192 {
                _ = board.prepareForNewContents(with: [.currentHostOnly])
                guard board.setString(text, forType: .string) else {
                    throw DriverError.action("synthetic QA clipboard")
                }
                let revision = board.changeCount
                defer {
                    if board.changeCount == revision {
                        _ = board.prepareForNewContents(with: [.currentHostOnly])
                        if let previous { _ = board.setString(previous, forType: .string) }
                    }
                }
                try key(0, flags: .maskCommand)
                try key(9, flags: .maskCommand)
                let deadline = Date().addingTimeInterval(3)
                while Date() < deadline {
                    if (try attr(composer(), "AXValue") as? String) == text { break }
                    guard NSWorkspace.shared.frontmostApplication?.processIdentifier == target?.processIdentifier else {
                        throw DriverError.action("QA app lost focus during paste")
                    }
                    RunLoop.current.run(until: Date().addingTimeInterval(0.06))
                }
                return "windowserver-paste"
            }
        }
        for character in text { try key(0, text: Array(String(character).utf16)) }
        return "windowserver-unicode"
    }

    private func launch() throws -> [String: Any] {
        guard target?.isTerminated != false else { throw DriverError.action("existing instance") }
        let bundle = directory.appendingPathComponent(spec.bundle)
        let executable = bundle.appendingPathComponent(spec.executable)
        let profile = directory.appendingPathComponent("profile-base")
        guard within(bundle, directory), within(executable, bundle), within(profile, directory),
              (try digest(executable)) == spec.sha256,
              Bundle(url: bundle)?.bundleIdentifier == spec.bundleID else {
            throw DriverError.unsafeJob
        }
        let options = NSWorkspace.OpenConfiguration()
        options.arguments = ["--profile-base", profile.path]
        options.createsNewApplicationInstance = true
        options.activates = true
        var opened: NSRunningApplication?
        var failure: Error?
        NSWorkspace.shared.openApplication(at: bundle, configuration: options) { value, error in
            opened = value
            failure = error
        }
        let deadline = Date().addingTimeInterval(20)
        while opened == nil && failure == nil && Date() < deadline {
            RunLoop.current.run(until: Date().addingTimeInterval(0.06))
        }
        if let failure { throw failure }
        guard let instance = opened, let actual = instance.executableURL,
              instance.bundleIdentifier == spec.bundleID, try digest(actual) == spec.sha256 else {
            throw DriverError.unsafeJob
        }
        target = instance
        return ["pid": instance.processIdentifier, "appTranslocation": actual.path.contains("/AppTranslocation/")]
    }

    func execute(_ request: Request) throws -> [String: Any] {
        if request.op == "permissions" { return trusted() }
        guard trusted().values.allSatisfy({ $0 }) else { throw DriverError.permission }
        switch request.op {
        case "launch":
            return try launch()
        case "status":
            guard let app = target, !app.isTerminated else { return ["running": false] }
            let root = AXUIElementCreateApplication(app.processIdentifier)
            let windows = attr(root, "AXWindows") as? [AXUIElement] ?? []
            let visible = windows.contains { (attr($0, "AXMinimized") as? Bool) != true }
            return ["running": true, "visible": visible, "pid": app.processIdentifier]
        case "value":
            guard let value = try attr(composer(), "AXValue") as? String else {
                throw DriverError.action("AXValue")
            }
            return ["value": value]
        case "focus":
            _ = try foreground()
            let node = try composer()
            guard AXUIElementSetAttributeValue(node, "AXFocused" as CFString, kCFBooleanTrue) == .success else {
                throw DriverError.action("focus composer")
            }
            return [:]
        case "type":
            guard let text = request.text, !text.isEmpty, text.utf16.count <= 256 else {
                throw DriverError.unsafeJob
            }
            return ["method": try enter(text)]
        case "press":
            guard let label = request.label, ["Новый диалог","Отправить","Стоп","Повторить сохранение"].contains(label) else {
                throw DriverError.unsafeJob
            }
            let node = try find(label, roles: ["AXButton"])
            guard (attr(node, "AXEnabled") as? Bool) != false,
                  AXUIElementPerformAction(node, "AXPress" as CFString) == .success else {
                throw DriverError.action(label)
            }
            return [:]
        case "has-text":
            guard let text = request.text, !text.isEmpty, text.utf16.count <= 256 else { throw DriverError.unsafeJob }
            let found = try tree().contains {
                strings($0, ["AXTitle","AXDescription","AXValue"]).contains { $0.contains(text) }
            }
            return ["found": found]
        case "quit":
            try key(12, flags: .maskCommand)
            return [:]
        case "finish":
            if let app = target, !app.isTerminated, !app.terminate() {
                throw DriverError.action("terminate isolated QA app")
            }
            return [:]
        default:
            throw DriverError.unsafeJob
        }
    }
}

do {
    let mode = try launchMode(Array(CommandLine.arguments.dropFirst()))
    if mode == .selfTest {
        try testLaunchModes()
        exit(0)
    }
    guard activeQAConsole() else { throw DriverError.permission }
    let home = FileManager.default.homeDirectoryForCurrentUser
    let qaRoot = home.appendingPathComponent("Library/Application Support/Kvalah QA")
    if mode == .finder {
        try showRunnerStatus(at: qaRoot)
        exit(0)
    }
    try checkOwnedRoot(qaRoot)
    if mode == .permissionProbe {
        exit(try cachePermissions(at: qaRoot, request: true) ? 0 : 3)
    }
    guard case .job(let attempt) = mode else { throw DriverError.unsafeJob }
    let directory = URL(fileURLWithPath: attempt, isDirectory: true).resolvingSymlinksInPath()
    let jobs = qaRoot.appendingPathComponent("jobs")
    guard within(directory, jobs),
          directory.lastPathComponent.range(of: "^attempt-[1-9][0-9]*$", options: .regularExpression) != nil,
          directory.deletingLastPathComponent().deletingLastPathComponent().path == jobs.resolvingSymlinksInPath().path else {
        throw DriverError.unsafeJob
    }
    let spec = try JSONDecoder().decode(Job.self, from: Data(contentsOf: directory.appendingPathComponent("driver.json")))
    guard spec.bundleID == "org.kvalah.workspace", spec.token.count == 64, spec.sha256.count == 64 else {
        throw DriverError.unsafeJob
    }
    let driver = Driver(directory: directory, spec: spec)
    let deadline = Date().addingTimeInterval(550)
    try writeJSON(trusted(), at: directory.appendingPathComponent("permissions.json"))
    guard trusted().values.allSatisfy({ $0 }) else { exit(3) }
    var sequence = 1
    while Date() < deadline {
        guard activeQAConsole() else { break }
        let command = directory.appendingPathComponent("command-\(sequence).json")
        if FileManager.default.fileExists(atPath: command.path) {
            let request = try JSONDecoder().decode(Request.self, from: Data(contentsOf: command))
            guard request.seq == sequence, request.token == spec.token else { throw DriverError.unsafeJob }
            let response = directory.appendingPathComponent("response-\(sequence).json")
            do { try writeJSON(["ok": true, "result": try driver.execute(request)], at: response) }
            catch { try writeJSON(["ok": false, "error": String(describing: error)], at: response) }
            try FileManager.default.removeItem(at: command)
            sequence += 1
            if request.op == "finish" { break }
        }
        RunLoop.current.run(until: Date().addingTimeInterval(0.08))
    }
    if let app = driver.target, !app.isTerminated { _ = app.terminate() }
} catch {
    FileHandle.standardError.write(Data("\(error)\n".utf8))
    exit(4)
}
