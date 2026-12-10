#if os(macOS)
import Darwin
import Foundation
import FrankenTermTerminal
import XCTest

final class PairedDesktopTests: XCTestCase {
    // The release driver supplies an empty, private directory with a short socket path.
    func testAttachToBundledDesktop() throws {
        let env = ProcessInfo.processInfo.environment
        guard let app = env["FT_PAIRED_DESKTOP_APP"] else {
            throw XCTSkip("Requires the unpacked Mac download")
        }
        let work = URL(fileURLWithPath: try XCTUnwrap(env["FT_PAIRED_DESKTOP_TEST_DIR"]))
        let socket = work.appendingPathComponent("mux.sock")
        let config = work.appendingPathComponent("frankenterm.toml")
        let marker = "FT-" + UUID().uuidString
        try """
        automatically_reload_config = false
        default_cwd = "\(work.path)"
        default_prog = ["/bin/sh", "-c", "echo \(marker) && exec /bin/sleep 30"]
        [[unix_domains]]
        name = "paired"
        socket_path = "\(socket.path)"
        """.write(to: config, atomically: true, encoding: .utf8)

        func executable(_ name: String, _ arguments: [String]) -> Process {
            let task = Process()
            task.executableURL = URL(fileURLWithPath: app).appendingPathComponent("Contents/MacOS/\(name)")
            task.currentDirectoryURL = work
            task.environment = [
                "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "LANG": "en_US.UTF-8",
                "HOME": work.path, "TMPDIR": work.path, "USER": NSUserName(), "SHELL": "/bin/sh",
                "XDG_CONFIG_HOME": work.path, "XDG_CACHE_HOME": work.path,
                "XDG_RUNTIME_DIR": work.path, "XDG_DATA_HOME": work.path, "XDG_STATE_HOME": work.path,
            ]
            task.arguments = arguments
            task.standardInput = FileHandle.nullDevice
            return task
        }
        func stop(_ task: Process) {
            if task.isRunning { task.terminate() }
            task.waitUntilExit()
        }

        let server = executable("frankenterm-mux-server", ["--config-file", config.path])
        try server.run()
        defer { stop(server) }
        let deadline = ContinuousClock.now + .seconds(15)
        while !FileManager.default.fileExists(atPath: socket.path) {
            guard server.isRunning, ContinuousClock.now < deadline else {
                return XCTFail("The packaged mux server did not open its private socket")
            }
            Thread.sleep(forTimeInterval: 0.05)
        }

        let attach = executable("ft", ["mobile", "attach", "--stdio", "--no-auto-start", "--socket", socket.path])
        let requests = Pipe(), responses = Pipe()
        attach.standardInput = requests
        attach.standardOutput = responses
        try attach.run()
        defer {
            try? requests.fileHandleForWriting.close()
            stop(attach)
        }

        let client = try NativeMuxClient()
        let input = responses.fileHandleForReading
        var selected: Int?
        while ContinuousClock.now < deadline {
            let bytes = try client.outgoing(limit: 65536)
            if !bytes.isEmpty { try requests.fileHandleForWriting.write(contentsOf: bytes) }
            var fd = pollfd(fd: input.fileDescriptor, events: Int16(POLLIN), revents: 0)
            let count = poll(&fd, 1, 100)
            if count == 0 || (count < 0 && errno == EINTR) { continue }
            guard count > 0 else { throw POSIXError(.EIO) }
            let reply = input.availableData
            guard !reply.isEmpty else { return XCTFail("The packaged mobile attach command exited") }
            try client.receive(reply)
            while let event = try client.nextEvent() {
                switch event {
                case .failed(let reason):
                    return XCTFail("The mobile client rejected the Mac download: \(reason)")
                case .panes(let panes) where selected == nil:
                    let pane = try XCTUnwrap(panes.first)
                    selected = pane.id
                    try client.show(pane: pane.id)
                case .output(let pane, _, _, let data) where pane == selected:
                    if data.range(of: Data(marker.utf8)) != nil {
                        try Data(marker.utf8).write(to: work.appendingPathComponent("received"))
                        return
                    }
                default:
                    break
                }
            }
        }
        XCTFail("The mobile client never displayed the existing Mac pane")
    }
}
#endif
