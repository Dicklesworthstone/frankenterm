import XCTest
import UIKit

// Exercise a recorded QR transfer or a saved .ftairgap through the app UI.
// Fresh keys sign on an unlocked device. Unexpected prompts must surface.
// Inputs via xcodebuild's TEST_RUNNER_ prefix (see apps/apple/README.md):
//   FT_UI_RECORDING_NAME and FT_UI_MACHINE_NAME for a recording in Files, or
//   FT_UI_AIRGAP_PATH (host path of the .ftairgap), FT_UI_AIRGAP_CODE,
//   FT_UI_WORKSPACE_NAME, FT_UI_MACHINE_NAME. Skipped when absent.
//   Set FT_UI_RESTORE_MACHINE_ID to choose a machine from a multi-machine review.
//   Set FT_UI_UNGROUPED_MACHINE_ID for a blocked machine outside every group.
//
// Every check reads text the remote shell produced: each command computes its
// marker, so the echoed command line itself can never satisfy the wait.
final class OfflineRestoreConnectUITests: XCTestCase {
    private struct Inputs { let path: String, code: String, workspace: String, machine: String }

    private func inputs() throws -> Inputs {
        let environment = ProcessInfo.processInfo.environment
        guard let path = environment["FT_UI_AIRGAP_PATH"], let code = environment["FT_UI_AIRGAP_CODE"],
              let workspace = environment["FT_UI_WORKSPACE_NAME"], let machine = environment["FT_UI_MACHINE_NAME"] else {
            throw XCTSkip("Set TEST_RUNNER_FT_UI_{AIRGAP_PATH,AIRGAP_CODE,WORKSPACE_NAME,MACHINE_NAME}")
        }
        return Inputs(path: path, code: code, workspace: workspace, machine: machine)
    }

    @MainActor
    private func snapshot(_ name: String) {
        let attachment = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        attachment.name = name; attachment.lifetime = .keepAlways
        add(attachment)
    }

    @MainActor
    private func launch() -> XCUIApplication {
        XCUIDevice.shared.orientation = .portrait
        let app = XCUIApplication()
        app.launch()
        return app
    }

    @MainActor
    private func savedWorkspace(_ app: XCUIApplication, _ inputs: Inputs) -> XCUIElement {
        app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH %@ AND label CONTAINS %@",
                                          "workspace.open.", inputs.workspace)).firstMatch
    }

    @MainActor
    private func signedInMachine(_ app: XCUIApplication, _ name: String) -> XCUIElement {
        app.buttons.matching(NSPredicate(format: "label IN %@",
            ["\(name), signed in, terminal not open", "\(name), connected"])).firstMatch
    }

    @MainActor
    private func pasteSavedCode(_ value: String, in app: XCUIApplication) {
        let paste = app.buttons["restore.pasteTransferCode"]
        XCTAssertTrue(paste.waitForExistence(timeout: 20))
        UIPasteboard.general.setItems([["public.utf8-plain-text": value]],
            options: [.localOnly: true, .expirationDate: Date().addingTimeInterval(60)])
        let enabled = XCTNSPredicateExpectation(predicate: NSPredicate(format: "isEnabled == true"), object: paste)
        XCTAssertEqual(XCTWaiter.wait(for: [enabled], timeout: 5), .completed)
        paste.tap()
    }

    @MainActor
    func testBothMacDownloadsCanBeSharedFromTheFirstScreen() throws {
        #if !targetEnvironment(simulator)
        throw XCTSkip("Copies download links to a disposable simulator's pasteboard.")
        #else
        let app = launch()
        let macApps = app.buttons["Mac Apps"]
        XCTAssertTrue(macApps.waitForExistence(timeout: 12))
        macApps.tap()
        for (share, download) in [("Share Mac Exporter Link", "Download Mac Exporter"),
                                  ("Share Mac Terminal Link", "Download FrankenTerm for Mac")] {
            XCTAssertTrue(app.descendants(matching: .any)[download].exists)
            let button = app.buttons[share]
            XCTAssertTrue(button.waitForExistence(timeout: 5))
            button.tap()
            let copy = app.descendants(matching: .any).matching(NSPredicate(format: "label == %@", "Copy")).firstMatch
            XCTAssertTrue(copy.waitForExistence(timeout: 10))
            copy.tap()
            XCTAssertTrue(button.waitForExistence(timeout: 10))
        }
        app.buttons["Done"].tap()
        XCTAssertTrue(macApps.waitForExistence(timeout: 5))
        #endif
    }

    @MainActor
    func testSavedFileReachesReviewByPastingItsCode() throws {
        let inputs = try inputs(), app = launch()
        app.open(URL(fileURLWithPath: inputs.path))
        XCTAssertTrue(app.buttons["Scan Transfer Code QR"].waitForExistence(timeout: 20))
        XCTAssertFalse(app.secureTextFields["Transfer code"].exists)
        pasteSavedCode(inputs.code, in: app)
        XCTAssertTrue(app.buttons.matching(NSPredicate(format: "label IN %@", ["Restore", "Restore Offline", "Replace"])).firstMatch.waitForExistence(timeout: 20))
        app.navigationBars["Restore"].buttons["Close"].tap()
    }

    @MainActor
    func testPhysicalScanHandsOffToAppleCameraOnAppSwitchAndDismissal() throws {
        #if targetEnvironment(simulator)
        throw XCTSkip("Requires the iPhone camera and Apple's Camera app.")
        #else
        let app = launch(), systemCamera = XCUIApplication(bundleIdentifier: "com.apple.camera")
        let live = app.descendants(matching: .any).matching(identifier: "restore.liveCamera").firstMatch
        for closeFirst in [false, true] {
            let scan = app.buttons["Scan My Mac"]
            if !scan.waitForExistence(timeout: 2) { app.buttons["Add machines"].tap() }
            scan.tap()
            XCTAssertTrue(live.waitForExistence(timeout: 12), "The visible scanner must acquire its rear camera.")
            if closeFirst { app.navigationBars["Restore"].buttons["Close"].tap() }
            systemCamera.activate()
            XCTAssertTrue(systemCamera.wait(for: .runningForeground, timeout: 10))
            let shutter = systemCamera.buttons.matching(NSPredicate(format:
                "identifier CONTAINS[c] %@ OR label IN %@", "shutter", ["Take Picture", "Take Photo", "Record Video"])).firstMatch
            XCTAssertTrue(shutter.waitForExistence(timeout: 10), "Apple Camera must expose its capture control.")
            app.activate()
            XCTAssertFalse(live.exists, "Returning to FrankenTerm must leave the old camera retired.")
            if !closeFirst { app.navigationBars["Restore"].buttons["Close"].tap() }
        }
        #endif
    }

    @MainActor
    private func restoreAndConnectButton(_ app: XCUIApplication) -> XCUIElement {
        if let id = ProcessInfo.processInfo.environment["FT_UI_RESTORE_MACHINE_ID"], !id.isEmpty {
            return app.buttons["restore.connectNow.\(id)"]
        }
        return app.buttons["restore.connectNow"]
    }

    @MainActor
    private func restore(_ app: XCUIApplication, _ inputs: Inputs, connectNow: Bool = false) {
        // Another installed build can own the system-wide file association.
        app.open(URL(fileURLWithPath: inputs.path))
        XCTAssertTrue(app.buttons["Scan Transfer Code QR"].waitForExistence(timeout: 20))
        snapshot("1-package-collected")
        pasteSavedCode(inputs.code, in: app)

        let confirm = connectNow ? restoreAndConnectButton(app) :
            app.buttons.matching(NSPredicate(format: "label IN %@", ["Restore", "Restore Offline"])).firstMatch
        XCTAssertTrue(confirm.waitForExistence(timeout: 30), "the unlocked package must reach its review")
        snapshot("2-review")
        confirm.tap()
        if connectNow { return }
        let done = app.buttons["Done"]
        XCTAssertTrue(done.waitForExistence(timeout: 30), "the restore must publish")
        snapshot("3-restored")
    }

    @MainActor
    func testRestoreReceiptOpensTheUngroupedMachineSettings() throws {
        guard let id = ProcessInfo.processInfo.environment["FT_UI_UNGROUPED_MACHINE_ID"], !id.isEmpty else {
            throw XCTSkip("Set TEST_RUNNER_FT_UI_UNGROUPED_MACHINE_ID to a blocked machine outside every group.")
        }
        let inputs = try inputs(), app = launch()
        restore(app, inputs)
        let settings = app.buttons["restore.settings.\(id)"]
        XCTAssertTrue(settings.waitForExistence(timeout: 15))
        settings.tap()
        let routeChoice = app.buttons["machine.route-choice.\(id)"]
        XCTAssertTrue(routeChoice.waitForExistence(timeout: 10))
        XCTAssertTrue(routeChoice.isHittable, "The requested machine must be the active settings page.")
        XCTAssertFalse(app.switches["machine.autoconnect.\(id)"].exists)
        XCTAssertFalse(app.descendants(matching: .any)["Terminal output"].exists)
    }

    @MainActor
    private func waitForTerminal(_ app: XCUIApplication, machine: String) -> XCUIElement {
        let terminal = app.descendants(matching: .any)["Terminal output"].firstMatch
        XCTAssertTrue(terminal.waitForExistence(timeout: 60), "the terminal surface must appear")
        XCTAssertTrue(chip(app, machine, "connected").waitForExistence(timeout: 10), "the strip shows the machine live")
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 20), "the terminal must be ready to type without another tap")
        XCTAssertFalse(app.alerts.firstMatch.exists, "a fresh connection must not require confirmation")
        let system = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        XCTAssertFalse(system.alerts.firstMatch.exists, "a fresh connection must not require system approval")
        snapshot("5-terminal")
        return terminal
    }

    /// An approved workspace can already be on screen after launch. From
    /// the list its primary button opens the named machine in one tap.
    @MainActor
    private func connect(_ app: XCUIApplication, _ inputs: Inputs) -> XCUIElement {
        let saved = savedWorkspace(app, inputs)
        if saved.waitForExistence(timeout: 3) { saved.tap() }
        return waitForTerminal(app, machine: inputs.machine)
    }

    @MainActor
    private func connectFromReceipt(_ app: XCUIApplication, _ inputs: Inputs) -> XCUIElement {
        let machine = app.buttons["Connect to \(inputs.machine)"]
        XCTAssertTrue(machine.waitForExistence(timeout: 20), "the restored machine opens directly from its receipt")
        machine.tap()
        return waitForTerminal(app, machine: inputs.machine)
    }

    /// A new launch returns to the terminal the last one showed and connects
    /// it again, without a tap. A test run on its own, with nothing saved
    /// yet, imports and connects first.
    @MainActor
    private func reopen(_ app: XCUIApplication, _ inputs: Inputs) -> XCUIElement {
        let terminal = app.descendants(matching: .any)["Terminal output"].firstMatch
        guard terminal.waitForExistence(timeout: 20) else {
            // Saved already: the list or the workspace's page is showing.
            if savedWorkspace(app, inputs).exists || app.navigationBars[inputs.workspace].exists {
                XCTFail("a relaunch must return to the terminal the last launch showed")
            } else {
                restore(app, inputs)
                return connectFromReceipt(app, inputs)
            }
            return connect(app, inputs)
        }
        XCTAssertTrue(chip(app, inputs.machine, "connected").waitForExistence(timeout: 60),
                      "the terminal a relaunch returns to connects again")
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 20), "the reopened terminal must take the keyboard")
        snapshot("4r-returned")
        return terminal
    }

    /// A machine's chip in the strip, by name and state.
    @MainActor
    private func chip(_ app: XCUIApplication, _ machine: String, _ state: String,
                      attention: String? = nil) -> XCUIElement {
        let status = "\(machine), \(state)"
        // Recovery attention is appended to the accessible label. Match the
        // complete machine/state fields, retaining any additional warning.
        let stateMatch = NSPredicate(format: "label == %@ OR label BEGINSWITH %@", status, status + ", ")
        guard let attention else { return app.buttons.matching(stateMatch).firstMatch }
        let attentionMatch = NSPredicate(format: "label ENDSWITH %@ OR label CONTAINS %@",
                                         ", " + attention, ", " + attention + ", ")
        return app.buttons.matching(NSCompoundPredicate(andPredicateWithSubpredicates:
            [stateMatch, attentionMatch])).firstMatch
    }

    @MainActor
    private func screen(_ terminal: XCUIElement) -> String { terminal.value as? String ?? "" }

    @MainActor
    @discardableResult
    private func waitFor(_ marker: String, in terminal: XCUIElement, timeout: TimeInterval = 15,
                       _ message: String) -> Bool {
        let shown = expectation(for: NSPredicate(format: "value CONTAINS %@", marker), evaluatedWith: terminal)
        let completed = XCTWaiter().wait(for: [shown], timeout: timeout) == .completed
        XCTAssertTrue(completed, "\(message); screen:\n\(screen(terminal))")
        return completed
    }

    /// After a hardware-key switch. In the simulator the key hides the software
    /// keyboard and the next terminal brings it back, which can resize the
    /// shell on screen a few times; its resize trap's lines then scroll its
    /// earlier output away. The machine's selected chip and any line only its
    /// shell prints (`-<who>`) prove the switch.
    @MainActor
    private func waitForSwitch(_ app: XCUIApplication, to machine: String, who: String,
                               in terminal: XCUIElement, _ message: String) {
        let selected = app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@ AND selected == true",
                                                        "\(machine), ")).firstMatch
        XCTAssertTrue(selected.waitForExistence(timeout: 10), "\(message): its chip is selected")
        waitFor("-\(who)", in: terminal, timeout: 10, message)
    }

    /// Fails if `marker` shows up within `timeout`.
    @MainActor
    private func never(_ marker: String, in terminal: XCUIElement, timeout: TimeInterval = 2, _ message: String) {
        let shown = XCTNSPredicateExpectation(predicate: NSPredicate(format: "value CONTAINS %@", marker), object: terminal)
        let appeared = XCTWaiter().wait(for: [shown], timeout: timeout) == .completed
        XCTAssertFalse(appeared, "\(message); screen:\n\(screen(terminal))")
    }

    /// The `SZ-<tag>-<rows>x<columns>` the shell printed for `tag` (the
    /// echoed command never matches).
    @MainActor
    private func reportedSize(_ terminal: XCUIElement, tag: Substring) -> (rows: Int, columns: Int)? {
        let text = screen(terminal)
        guard let start = text.range(of: "SZ-\(tag)-", options: .backwards)?.upperBound,
              let match = text[start...].prefixMatch(of: /(\d+)x(\d+)/),
              let rows = Int(match.1), let columns = Int(match.2) else { return nil }
        return (rows, columns)
    }

    /// Asks the shell for its size and returns its answer. Each question has
    /// its own tag, so an earlier answer still on screen never counts; while
    /// the answer is still `previous`, it asks again, three times at most.
    @MainActor
    private func shellSize(_ app: XCUIApplication, _ terminal: XCUIElement,
                           unlike previous: (rows: Int, columns: Int)? = nil) -> (rows: Int, columns: Int)? {
        var size: (rows: Int, columns: Int)?
        for _ in 0..<3 {
            let tag = UUID().uuidString.prefix(6)
            app.typeText("clear; echo SZ-\(tag)-$(stty size | tr ' ' x)\n")
            for _ in 0..<5 {
                size = reportedSize(terminal, tag: tag)
                if size != nil { break }
                sleep(1)
            }
            if let size, previous.map({ $0 != size }) ?? true { return size }
            sleep(1)
        }
        return size
    }

    @MainActor
    func testRecordedSendOpensAFocusedShellInOneTap() throws {
        let environment = ProcessInfo.processInfo.environment
        guard let name = environment["FT_UI_RECORDING_NAME"], !name.isEmpty,
              let machine = environment["FT_UI_MACHINE_NAME"], !machine.isEmpty else {
            throw XCTSkip("Set TEST_RUNNER_FT_UI_{RECORDING_NAME,MACHINE_NAME} for a live QR recording in Files")
        }
        continueAfterFailure = false
        let app = launch()
        let addMachines = app.buttons["Add machines"]
        XCTAssertTrue(addMachines.waitForExistence(timeout: 15))
        addMachines.tap()
        app.buttons["Open a Workspace or Results File"].tap()
        let movie = app.descendants(matching: .any).matching(
            NSPredicate(format: "label BEGINSWITH[c] %@", name)).firstMatch
        if !movie.waitForExistence(timeout: 2) {
            let local = app.descendants(matching: .any).matching(
                NSPredicate(format: "label == %@", "On My iPhone")).firstMatch
            if !local.exists, app.buttons["Browse"].firstMatch.waitForExistence(timeout: 3) {
                app.buttons["Browse"].firstMatch.tap()
            }
            if local.waitForExistence(timeout: 4) { local.tap() }
        }
        XCTAssertTrue(movie.waitForExistence(timeout: 10))
        movie.tap()
        let connect = restoreAndConnectButton(app)
        XCTAssertTrue(connect.waitForExistence(timeout: 120), "the recording must unlock itself")
        if connect.identifier == "restore.connectNow" {
            XCTAssertTrue(app.staticTexts[machine].firstMatch.exists)
        } else {
            XCTAssertEqual(connect.label, "Restore and connect to \(machine)")
            XCTAssertFalse(app.buttons["restore.connectNow"].exists)
            XCTAssertFalse(app.buttons["Save Scan Progress"].exists)
            XCTAssertFalse(app.buttons["Export QR Progress to Files…"].exists)
            snapshot("choose-machine")
        }
        connect.tap()
        let terminal = waitForTerminal(app, machine: machine)
        app.typeText("echo FRANKEN-$((6*7))\n")
        waitFor("FRANKEN-42", in: terminal, timeout: 30, "the shell must accept input immediately")
        // SSH opens at 80 by 24. Let the first keyboard resize reach the
        // remote PTY before accepting a portrait phone's dimensions.
        let phone = UIDevice.current.userInterfaceIdiom == .phone
        let size = try XCTUnwrap(shellSize(app, terminal, unlike: phone ? (24, 80) : nil))
        XCTAssertGreaterThan(size.rows, 0)
        XCTAssertGreaterThan(size.columns, 0)
        if phone {
            XCTAssertFalse(size == (24, 80), "the shell must resize to fit the phone")
        }
        let dimensions = XCTAttachment(string: "\(size.rows) rows, \(size.columns) columns")
        dimensions.name = "Remote PTY"
        dimensions.lifetime = .keepAlways
        add(dimensions)
        snapshot("recording-shell-size")

        // The saved list must get back to the chosen shell without opening
        // the initial machine, navigating through settings or starting over.
        app.typeText("export FT_RETURN=$((7*9)) && echo MARK-$FT_RETURN\n")
        waitFor("MARK-63", in: terminal, "the selected shell has a private marker")
        func returnToList() {
            for _ in 0..<3 where !addMachines.exists {
                app.navigationBars.buttons.element(boundBy: 0).tap()
                _ = addMachines.waitForExistence(timeout: 3)
            }
            XCTAssertTrue(addMachines.waitForExistence(timeout: 5))
        }
        returnToList()
        let reopen = app.buttons.matching(NSPredicate(format:
            "(identifier BEGINSWITH %@ OR identifier BEGINSWITH %@) AND label CONTAINS %@",
            "workspace.open.", "workspace.machine.", "Connect to \(machine)")).firstMatch
        XCTAssertTrue(reopen.waitForExistence(timeout: 10), "the saved list must name the chosen machine")
        snapshot("saved-machines")
        reopen.tap()
        let resumed = waitForTerminal(app, machine: machine)
        app.typeText("echo SAME-$FT_RETURN\n")
        waitFor("SAME-63", in: resumed, "one tap must return to the same live shell with keyboard focus")

        #if targetEnvironment(simulator)
        // The simulator has no rear camera. Its unavailable message proves
        // that only explicit disconnection continued the original request.
        func startBlockedScan() {
            returnToList()
            let scan = app.buttons["workspace.scan"]
            XCTAssertTrue(scan.waitForExistence(timeout: 5))
            XCTAssertEqual(scan.label, "Scan My Mac")
            XCTAssertTrue(scan.isHittable, "the saved list must expose the scanner without opening a menu")
            scan.tap()
            XCTAssertTrue(app.buttons["Disconnect Sessions and Scan"].waitForExistence(timeout: 15))
        }
        startBlockedScan()
        app.buttons["Cancel Restore"].tap()
        XCTAssertTrue(reopen.waitForExistence(timeout: 10))
        reopen.tap()
        let kept = waitForTerminal(app, machine: machine)
        app.typeText("echo KEPT-$FT_RETURN\n")
        waitFor("KEPT-63", in: kept, "cancelling a scan must keep the original session alive")
        startBlockedScan()
        app.buttons["Disconnect Sessions and Scan"].tap()
        let unavailable = app.staticTexts.matching(NSPredicate(format: "label CONTAINS %@",
            "The rear camera is unavailable")).firstMatch
        XCTAssertTrue(unavailable.waitForExistence(timeout: 15), "there must be no second Scan My Mac tap")
        app.navigationBars["Restore"].buttons["Close"].tap()
        XCTAssertTrue(reopen.waitForExistence(timeout: 10))
        #endif
    }

    @MainActor
    func test1RestoreEncryptedWorkspaceAndConnectToItsMachine() throws {
        let inputs = try inputs()
        continueAfterFailure = false
        let app = launch()
        let connectNow = ProcessInfo.processInfo.environment["FT_UI_RESTORE_AND_CONNECT"] == "1"
        restore(app, inputs, connectNow: connectNow)
        let terminal = connectNow ? waitForTerminal(app, machine: inputs.machine) : connectFromReceipt(app, inputs)

        // Keystrokes leave through SSH; only the remote shell can turn the
        // arithmetic into 42, and the result is read from the admitted frame.
        app.typeText("echo FRANKEN-$((6*7))\n")
        waitFor("FRANKEN-42", in: terminal, timeout: 30, "a typed command must run in the remote shell")
        snapshot("6-command-output")

        // The machine's theme is the terminal's palette: an empty area shows
        // the theme background rather than the engine default.
        if let expected = ProcessInfo.processInfo.environment["FT_UI_THEME_BACKGROUND"].flatMap(rgb) {
            let shown = sample(terminal, x: 0.9, y: 0.45)
            XCTAssertTrue(zip(shown, expected).allSatisfy { abs($0 - $1) <= 6 },
                          "terminal background \(shown) must be the theme's \(expected)")
        }

        // Select Output, under More, shows the received viewport as read-only text.
        app.buttons["terminal.more"].tap()
        app.buttons["Select Output"].tap()
        let captured = app.textViews["Captured terminal output"]
        XCTAssertTrue(captured.waitForExistence(timeout: 10), "Select Output must show the captured viewport")
        XCTAssertTrue((captured.value as? String ?? "").contains("FRANKEN-42"), "the capture holds the shell's output")
        snapshot("6b-select-output")
        app.buttons["Done"].tap()
        XCTAssertTrue(captured.waitForNonExistence(timeout: 5), "Done returns to the terminal")
    }

    /// The previous launch can be left on the workspace list with no terminal bookmark.
    /// A workspace configured to open on launch still goes directly to its initial machine.
    @MainActor
    func test2AAutomaticWorkspaceOpensFromTheListAndOnColdLaunch() throws {
        guard ProcessInfo.processInfo.environment["FT_UI_CONNECT_ON_OPEN"] == "1" else {
            throw XCTSkip("Set TEST_RUNNER_FT_UI_CONNECT_ON_OPEN for a workspace with automatic entry enabled")
        }
        let inputs = try inputs()
        var app = launch()
        let saved = savedWorkspace(app, inputs)
        var returningToLiveShell = false
        func returnToList() {
            let list = app.buttons["Add machines"]
            for _ in 0..<3 where !list.exists {
                app.navigationBars.buttons.element(boundBy: 0).tap()
                _ = list.waitForExistence(timeout: 3)
            }
            XCTAssertTrue(saved.waitForExistence(timeout: 10))
        }
        if !saved.waitForExistence(timeout: 3) {
            let surface = app.descendants(matching: .any)["Terminal output"].firstMatch
            if !surface.waitForExistence(timeout: 5) {
                restore(app, inputs)
                app.buttons["Done"].tap()
            } else {
                _ = waitForTerminal(app, machine: inputs.machine)
                app.typeText("export PHONE_VISIT=alive\n")
                returningToLiveShell = true
                returnToList()
            }
        }
        XCTAssertTrue(saved.waitForExistence(timeout: 10))
        saved.tap()
        let opened = waitForTerminal(app, machine: inputs.machine)
        app.typeText("echo LIST-$((6*7))\n")
        waitFor("LIST-42", in: opened, "one tap on the saved workspace opens a shell")
        if returningToLiveShell {
            app.typeText("echo RETAINED-$PHONE_VISIT\n")
            waitFor("RETAINED-alive", in: opened, "opening the same machine returns to the running shell")
        }
        snapshot("one-tap-saved-shell")
        returnToList()
        app.terminate()
        app = launch()
        let automatic = waitForTerminal(app, machine: inputs.machine)
        app.typeText("echo COLD-$((6*7))\n")
        waitFor("COLD-42", in: automatic, "an opted-in workspace opens its shell at launch without a tap")

        if let second = ProcessInfo.processInfo.environment["FT_UI_SECOND_MACHINE_NAME"] {
            let machine = signedInMachine(app, second)
            XCTAssertTrue(machine.waitForExistence(timeout: 60))
            machine.tap()
            XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 30), "the selected shell accepts typing")
            app.typeText("echo OPEN-$((7*7))\n")
            waitFor("OPEN-49", in: automatic, "the selected machine has an open shell before leaving")
            app.terminate()
            app = launch()
            let selected = app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@ AND selected == true",
                                                           second + ", ")).firstMatch
            XCTAssertTrue(selected.waitForExistence(timeout: 30), "a cold launch restores the last machine")
            let resumed = app.descendants(matching: .any)["Terminal output"].firstMatch
            XCTAssertTrue(resumed.waitForExistence(timeout: 60), "the previously open manual shell needs no tap")
            XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 30), "the restored shell accepts typing")
            app.typeText("echo RESUMED-$((7*7))\n")
            waitFor("RESUMED-49", in: resumed, "the restored terminal takes input directly")
            signedInMachine(app, inputs.machine).tap()
            _ = waitForTerminal(app, machine: inputs.machine)
        }
    }

    @MainActor
    func test2BSystemPasteWorksWithTheKeyboardHidden() throws {
        let inputs = try inputs()
        let app = launch()
        let terminal = reopen(app, inputs)
        let keyboard = app.keyboards.firstMatch
        if keyboard.exists { app.buttons["terminal.keyboard.hide"].tap() }
        XCTAssertTrue(keyboard.waitForNonExistence(timeout: 5))
        let command = "echo PHONE-PASTE-$((6*7))"
        UIPasteboard.general.setItems([["public.utf8-plain-text": command]],
                                      options: [.localOnly: true, .expirationDate: Date().addingTimeInterval(120)])
        let paste = app.buttons["terminal.paste"].firstMatch
        XCTAssertTrue(paste.waitForExistence(timeout: 10))
        let enabled = XCTNSPredicateExpectation(predicate: NSPredicate(format: "enabled == true"), object: paste)
        XCTAssertEqual(XCTWaiter.wait(for: [enabled], timeout: 10), .completed)
        paste.tap()
        let allowPaste = XCUIApplication(bundleIdentifier: "com.apple.springboard").alerts.buttons["Allow Paste"]
        XCTAssertFalse(allowPaste.waitForExistence(timeout: 2), "tapping Paste must authorize the transfer itself")
        waitFor("PHONE-PASTE-$", in: terminal, "the system paste control delivers the command immediately")
        XCTAssertFalse(keyboard.exists)
        XCTAssertFalse(screen(terminal).contains("PHONE-PASTE-42"))
        snapshot("paste-without-keyboard")
        terminal.tap()
        XCTAssertTrue(keyboard.waitForExistence(timeout: 10))
        app.typeText("\n")
        waitFor("PHONE-PASTE-42", in: terminal, "the remote shell runs the pasted command when Return is pressed")
    }

    private func rgb(_ hex: String) -> [Int]? {
        guard hex.count == 7, let value = Int(hex.dropFirst(), radix: 16) else { return nil }
        return [value >> 16 & 0xFF, value >> 8 & 0xFF, value & 0xFF]
    }

    /// The sRGB color at a unit point (top-left origin) of an element's screenshot.
    @MainActor
    private func sample(_ element: XCUIElement, x: CGFloat, y: CGFloat) -> [Int] {
        guard let image = element.screenshot().image.cgImage,
              let space = CGColorSpace(name: CGColorSpace.sRGB) else { return [] }
        var pixel = [UInt8](repeating: 0, count: 4)
        let column = CGFloat(Int(x * CGFloat(image.width))), row = CGFloat(Int(y * CGFloat(image.height)))
        pixel.withUnsafeMutableBytes { bytes in
            let context = CGContext(data: bytes.baseAddress, width: 1, height: 1, bitsPerComponent: 8, bytesPerRow: 4,
                                    space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
            context?.draw(image, in: CGRect(x: -column, y: row + 1 - CGFloat(image.height),
                                            width: CGFloat(image.width), height: CGFloat(image.height)))
        }
        return pixel.prefix(3).map(Int.init)
    }

    @MainActor
    private func readyShell(_ app: XCUIApplication, inputs: Inputs) -> XCUIElement? {
        let terminal = reopen(app, inputs)
        // A reopened terminal may still show the previous run's edit markers.
        let tag = UUID().uuidString.prefix(6)
        app.typeText("clear; echo READY-\(tag)-$((40+2))\n")
        guard waitFor("READY-\(tag)-42", in: terminal, timeout: 30, "the shell must accept input") else { return nil }
        return terminal
    }

    /// Run the real shell edits independently of rotation, backgrounding and Safari.
    @MainActor
    func test2CArrowPadDragTapAndHoldInShell() throws {
        let inputs = try inputs()
        let app = launch()
        guard let terminal = readyShell(app, inputs: inputs) else { return }
        checkArrowPad(app, terminal: terminal)
        snapshot("arrow-pad-shell-edits")
    }

    @MainActor
    private func checkArrowPad(_ app: XCUIApplication, terminal: XCUIElement) {
        // Drag straight from the closed pad. A hold must repeat to the start,
        // and lifting must leave the shortcut row in place.
        let pad = app.buttons["terminal.key.Arrow pad"]
        XCTAssertTrue(pad.isHittable)
        app.typeText("cho DRAG-$((6*7))")
        let thumb = pad.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
        thumb.press(forDuration: 0.05, thenDragTo: thumb.withOffset(CGVector(dx: -60, dy: 0)),
                    withVelocity: .fast, thenHoldForDuration: 3)
        XCTAssertTrue(app.buttons["terminal.key.Control modifier"].isHittable)
        app.typeText("e\n")
        waitFor("DRAG-42", in: terminal, "dragging the pad left must repeat without a tap or an extra key on release")

        // Left arrow edits the line: 402 becomes 40+2 only if the cursor moved.
        app.typeText("echo ARROW-$((402))")
        pad.tap()
        for _ in 0..<3 { app.buttons["terminal.key.Left arrow"].tap() }
        app.typeText("+\n")
        waitFor("ARROW-42", in: terminal, "the accessory Left arrow must move the line editor's cursor")

        // A held Left arrow repeats: only a repeat walks the cursor back over
        // the whole line, so the missing "ec" lands at its start.
        app.typeText("ho HOLD-$((40+2))")
        app.buttons["terminal.key.Left arrow"].press(forDuration: 3)
        app.typeText("ec\n")
        waitFor("HOLD-42", in: terminal, "a held accessory Left arrow must repeat to the line's start")
        pad.tap()
    }

    @MainActor
    func test2TerminalKeysFullScreenRotationAndBackground() throws {
        let inputs = try inputs()
        let app = launch()
        guard let terminal = readyShell(app, inputs: inputs) else { return }

        // Ctrl from the accessory row: without a delivered ^C the sleep keeps
        // the typed-ahead echo waiting for 30 s, well past this wait. The
        // row's keys are found by identifier: an iPad's keyboard has its own
        // Tab, Escape and hide keys.
        app.typeText("sleep 30\n")
        app.buttons["terminal.key.Control modifier"].tap()
        app.typeText("c")
        app.typeText("echo CTRL-$((40+2))\n")
        waitFor("CTRL-42", in: terminal, timeout: 10, "Ctrl+C from the accessory row must interrupt the shell")

        checkArrowPad(app, terminal: terminal)

        // Tab completes the only /usr entry starting with "shar"; without it cd fails.
        app.typeText("cd /usr/shar")
        app.buttons["terminal.key.Tab"].tap()
        app.typeText(" && echo TAB-$(basename $PWD) && cd\n")
        waitFor("TAB-share", in: terminal, "the accessory Tab must reach shell completion")

        // Non-ASCII text arrives as UTF-8 and is drawn back.
        app.typeText("printf '%s-%s\\n' café 日本\n")
        waitFor("café-日本", in: terminal, "typed Unicode must round-trip through the shell")

        // Dismissing the keyboard retires its input; a tap on the terminal
        // establishes a new input focus on the same session.
        app.buttons["terminal.keyboard.hide"].tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForNonExistence(timeout: 5), "the keyboard must go away")
        terminal.tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 10), "a tap must bring the keyboard back")
        app.typeText("echo BACK-$((40+2))\n")
        waitFor("BACK-42", in: terminal, "the session must accept input again after the keyboard returns")

        // Dragging down scrolls back through history; the button returns live.
        app.typeText("for i in $(seq 1 60); do echo UIH-$i; done\n")
        waitFor("UIH-60", in: terminal, "the shell must print its lines")
        func rows() -> [String] { screen(terminal).components(separatedBy: "\n") }
        for _ in 0..<6 where !rows().contains("UIH-1") {
            terminal.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.15))
                .press(forDuration: 0.05, thenDragTo: terminal.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.85)))
        }
        XCTAssertTrue(rows().contains("UIH-1"), "dragging down must reach the first lines; screen:\n\(screen(terminal))")
        XCTAssertFalse(rows().contains("UIH-60"))
        snapshot("6c-history")
        app.buttons["Return to live output"].tap()
        waitFor("UIH-60", in: terminal, "the button must return to live output")
        XCTAssertTrue(app.buttons["Return to live output"].waitForNonExistence(timeout: 5), "live output hides the button")
        app.typeText("echo LIVE-$((40+2))\n")
        waitFor("LIVE-42", in: terminal, "typing works again on the live screen")

        // A full-screen program on the alternate screen, left with Esc: if Esc
        // is lost, ":q!" is inserted as text and vim never exits.
        app.typeText("vim -u NONE -N --cmd 'set shortmess+=I'; printf '\\nFT-VIM-EXIT-%s\\n' $((40+2))\n")
        waitFor("\n~\n~\n~", in: terminal, "vim must draw its empty buffer")
        snapshot("7-vim")
        app.typeText("iFT-INSERT")
        waitFor("FT-INSERT", in: terminal, "vim must accept insert-mode input before Escape")
        app.buttons["terminal.key.Escape"].tap()
        app.typeText(":q!\n")
        waitFor("FT-VIM-EXIT-42", in: terminal,
                "the remote shell must confirm Vim exited before the next command")
        app.typeText("echo ESC-$((40+2))\n")
        waitFor("ESC-42", in: terminal, "Esc must leave insert mode so :q! exits vim")
        XCTAssertFalse(screen(terminal).contains("FT-INSERT"), "leaving vim must restore the primary screen")

        // Rotation changes the remote PTY: landscape has more columns, fewer rows.
        let portrait = try XCTUnwrap(shellSize(app, terminal), "the shell must report its size; screen:\n\(screen(terminal))")
        XCUIDevice.shared.orientation = .landscapeLeft
        sleep(2)
        let landscape = try XCTUnwrap(shellSize(app, terminal, unlike: portrait), screen(terminal))
        snapshot("8-landscape")
        XCTAssertGreaterThanOrEqual(landscape.rows, 2, "the keyboard must leave room for output above the prompt")
        XCTAssertGreaterThan(landscape.columns, portrait.columns, "landscape must widen the PTY")
        XCTAssertLessThan(landscape.rows, portrait.rows, "landscape must shorten the PTY")
        XCUIDevice.shared.orientation = .portrait

        // A quick trip to the home screen keeps the session: the same shell
        // (its variable still set) answers on return.
        app.typeText("export FT_KEPT=yes\n")
        XCUIDevice.shared.press(.home)
        sleep(3)
        app.activate()
        snapshot("9-after-background")
        terminal.tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 30), "the session takes the keyboard again")
        app.typeText("echo KEPT-$FT_KEPT\n")
        waitFor("KEPT-yes", in: terminal, timeout: 30, "the same session runs commands after the background trip")
        snapshot("10-kept")

        // A tapped link shows where it goes and opens only on a second tap:
        // Cancel leaves typing as it was; Open hands the address to Safari,
        // and the session is still there on return. The link is the top
        // row's first 15 columns; the shell's size places the tap.
        let size = try XCTUnwrap(shellSize(app, terminal), "the shell must report its size; screen:\n\(screen(terminal))")
        app.typeText(#"clear; printf '\033]8;;https://example.com/ft-ui/%d\033\\LINK-%d-LINK-%d\033]8;;\033\\\n' $((6*7)) $((6*7)) $((6*7))"# + "\n")
        waitFor("LINK-42-LINK-42", in: terminal, "the shell must print the link")
        let link = terminal.coordinate(withNormalizedOffset: CGVector(dx: 4.5 / Double(size.columns), dy: 0.5 / Double(size.rows)))
        link.tap()
        let destination = app.staticTexts["https://example.com/ft-ui/42"]
        XCTAssertTrue(destination.waitForExistence(timeout: 10), "a tap on the link must show where it goes")
        XCTAssertTrue(app.buttons["Copy Link"].exists)
        snapshot("11-link")
        // The choices show in a popover by the link (iPhone too, on iOS 26),
        // put away by a tap outside it; a sheet would have Cancel.
        if app.buttons["Cancel"].exists { app.buttons["Cancel"].tap() } else { app.otherElements["PopoverDismissRegion"].tap() }
        XCTAssertTrue(destination.waitForNonExistence(timeout: 5), "Cancel puts the choices away")
        app.typeText("echo AFTER-$((40+2))\n")
        waitFor("AFTER-42", in: terminal, "typing goes on after the choices are put away")

        link.tap()
        let open = app.buttons["Open"].firstMatch
        XCTAssertTrue(open.waitForExistence(timeout: 10), "a web address offers Open")
        open.tap()
        let safari = XCUIApplication(bundleIdentifier: "com.apple.mobilesafari")
        XCTAssertTrue(safari.wait(for: .runningForeground, timeout: 20), "Open must hand the address to Safari")
        snapshot("12-opened")
        app.activate()
        terminal.tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 30), "the session takes the keyboard again")
        app.typeText("echo OPENED-$FT_KEPT\n")
        waitFor("OPENED-yes", in: terminal, timeout: 30, "the same session runs commands after Safari")
    }

    /// M1 through the machine strip (numbered to run after the journeys above;
    /// XCTest runs a class's tests in name order, and only the first imports):
    /// with two machines restored, opening the first signs the second in
    /// in the background; choosing it opens its own shell, and switching
    /// back finds the first as it was. Typing reaches only the machine on
    /// screen.
    @MainActor
    func test3MachineStripSwitchesBetweenConnectedMachines() throws {
        let inputs = try inputs()
        guard let second = ProcessInfo.processInfo.environment["FT_UI_SECOND_MACHINE_NAME"] else {
            throw XCTSkip("Set TEST_RUNNER_FT_UI_SECOND_MACHINE_NAME for a package with a second machine")
        }
        let app = launch()
        let terminal = reopen(app, inputs)
        app.typeText("export FT_WHO=first; echo WHO-$FT_WHO-$((1+1))\n")
        waitFor("WHO-first-2", in: terminal, timeout: 30, "the first machine's shell must run")

        let secondChip = signedInMachine(app, second)
        XCTAssertTrue(secondChip.waitForExistence(timeout: 60), "the second machine signs in in the background")
        snapshot("11-second-machine-ready")
        secondChip.tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 30), "the second session must take the keyboard")
        let screen = app.descendants(matching: .any)["Terminal output"].firstMatch
        // Each shell says when its terminal is resized: switching machines
        // with the keyboard up must not resize either of them.
        app.typeText("export FT_WHO=second; trap 'echo WINCH-$FT_WHO' WINCH; echo WHO-$FT_WHO-$((2+2))\n")
        waitFor("WHO-second-4", in: screen, timeout: 30, "the second machine's shell must run")
        XCTAssertFalse(self.screen(screen).contains("WHO-first-2"), "the second machine has its own screen")
        snapshot("12-second-terminal")

        chip(app, inputs.machine, "connected").tap()
        waitFor("WHO-first-2", in: screen, timeout: 10, "returning keeps the first machine's screen")
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 10), "the returned machine gets the keyboard")
        app.typeText("trap 'echo WINCH-$FT_WHO' WINCH; echo AGAIN-$FT_WHO-$((3+3))\n")
        waitFor("AGAIN-first-6", in: screen, timeout: 30, "typing after the switch reaches the first machine's shell")
        snapshot("13-back-to-first")

        // The keyboard stays up from one machine to the next, so switching
        // on the strip resizes neither terminal.
        app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", "\(second), connected")).firstMatch.tap()
        waitFor("WHO-second-4", in: screen, timeout: 10, "the strip shows the second machine again")
        never("WINCH-second", in: screen, "switching resized the second machine's terminal")
        chip(app, inputs.machine, "connected").tap()
        waitFor("AGAIN-first-6", in: screen, timeout: 10, "the strip shows the first machine again")
        never("WINCH-first", in: screen, "switching resized the first machine's terminal")
        XCTAssertTrue(app.keyboards.firstMatch.exists, "the keyboard stayed up")

        // A hardware keyboard switches too: ⇧⌘] and ⇧⌘[ step through the strip.
        app.typeKey("]", modifierFlags: [.command, .shift])
        waitForSwitch(app, to: second, who: "second", in: screen, "⇧⌘] shows the next machine")
        XCTAssertFalse(self.screen(screen).contains("AGAIN-first-6"), "the next machine has its own screen")
        app.typeKey("[", modifierFlags: [.command, .shift])
        waitForSwitch(app, to: inputs.machine, who: "first", in: screen, "⇧⌘[ comes back to the first machine")
        app.typeText("echo KEYS-$FT_WHO-$((4+4))\n")
        waitFor("KEYS-first-8", in: screen, timeout: 30, "typing after a keyboard switch reaches the machine on screen")
        // A hardware key hides the software keyboard, which resizes the
        // terminal just before the switch; the machine left redraws. That is
        // not news.
        XCTAssertFalse(chip(app, second, "connected", attention: "New output").waitForExistence(timeout: 2),
                       "a machine just left is not marked for its redraw")
        snapshot("14-keyboard-switch")

        // Each shell keeps changing one row until Enter returns it to its prompt.
        // A slow keyboard handoff cannot put all of its output before the switch.
        func startOutput(_ label: String, who: String) {
            let command = #"for n in {1..900}; do printf '\r\#(label)-%s-%s' "$FT_WHO" "$n"; "#
                + "read -t 1 reply && break; done; "
                + #"printf '\nENDED-\#(label)-%s\n' "$FT_WHO""#
            app.typeText(command + "\n")
            waitFor("\(label)-\(who)-", in: screen, "the remote program is drawing before the switch")
        }
        func stopOutput(_ label: String, who: String) {
            app.typeText("\n")
            waitFor("ENDED-\(label)-\(who)", in: screen, "the returned shell accepts input and finishes its program")
        }
        startOutput("AWAY", who: "first")
        app.typeKey("]", modifierFlags: [.command, .shift])
        waitForSwitch(app, to: second, who: "second", in: screen, "⇧⌘] shows the next machine")
        let marked = chip(app, inputs.machine, "connected", attention: "New output")
        XCTAssertTrue(marked.waitForExistence(timeout: 20), "the first machine printed while away and is marked")
        XCTAssertFalse(chip(app, second, "connected", attention: "New output").exists, "the machine on screen is never marked")
        snapshot("15-unread-mark")
        // The fleet overview's New output filter lists the marked machine alone.
        app.buttons["terminal.fleet.open"].tap()
        XCTAssertTrue(app.navigationBars["Fleet Overview"].waitForExistence(timeout: 10), "the fleet overview opens")
        app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", "Show at refresh")).firstMatch.tap()
        app.buttons["New output"].firstMatch.tap()
        func overviewRow(_ machine: String) -> XCUIElement {
            app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@ AND label CONTAINS %@", machine, "New output")).firstMatch
        }
        XCTAssertTrue(overviewRow(inputs.machine).waitForExistence(timeout: 10), "the overview marks the machine that printed")
        XCTAssertFalse(overviewRow(second).exists, "the machine on screen is not listed as new output")
        snapshot("15a-overview-new-output")
        app.navigationBars["Fleet Overview"].buttons["Done"].tap()
        XCTAssertTrue(app.navigationBars["Fleet Overview"].waitForNonExistence(timeout: 10), "the overview closes")
        // The strip then ends in Next New Output, which goes to it.
        let nextNew = app.buttons["terminal.unseen.next"]
        XCTAssertTrue(nextNew.waitForExistence(timeout: 5), "Next New Output is offered while a machine is marked")
        nextNew.tap()
        waitFor("AWAY-first-", in: screen, timeout: 10, "Next New Output leads to the new output")
        stopOutput("AWAY", who: "first")
        XCTAssertTrue(chip(app, inputs.machine, "connected").waitForExistence(timeout: 5), "being on screen clears the mark")
        XCTAssertFalse(chip(app, inputs.machine, "connected", attention: "New output").exists,
                       "viewing the first machine clears its unseen-output reason")
        XCTAssertTrue(nextNew.waitForNonExistence(timeout: 5), "with nothing unseen, Next New Output goes away")
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 10), "the returned machine gets the keyboard")

        // ⌘J does the same from a hardware keyboard, here to the second machine.
        app.typeKey("]", modifierFlags: [.command, .shift])
        waitForSwitch(app, to: second, who: "second", in: screen, "⇧⌘] shows the second machine")
        startOutput("LATER", who: "second")
        app.typeKey("[", modifierFlags: [.command, .shift])
        waitForSwitch(app, to: inputs.machine, who: "first", in: screen, "⇧⌘[ shows the first machine")
        XCTAssertTrue(chip(app, second, "connected", attention: "New output").waitForExistence(timeout: 20),
                      "the second machine printed while away and is marked")
        app.typeKey("j", modifierFlags: .command)
        waitFor("LATER-second-", in: screen, timeout: 10, "⌘J leads to the new output")
        stopOutput("LATER", who: "second")
        XCTAssertTrue(chip(app, second, "connected").waitForExistence(timeout: 5), "being on screen clears the mark")
        XCTAssertFalse(chip(app, second, "connected", attention: "New output").exists,
                       "viewing the second machine clears its unseen-output reason")
        app.typeKey("j", modifierFlags: .command)
        never("AWAY-first-", in: screen, "with nothing unseen, ⌘J stays put")
        snapshot("15b-next-new-output")
        app.typeText("echo STAY-$FT_WHO-$((7+7))\n")
        waitFor("STAY-second-14", in: screen, timeout: 30, "typing after ⌘J reaches the machine it showed")
        // Later tests relaunch into the first machine. (Its screen may have
        // scrolled: hardware keys hide the keyboard, and its shell traps the
        // resize, so a fresh line proves the switch.)
        chip(app, inputs.machine, "connected").tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 10), "the returned machine gets the keyboard")
        app.typeText("echo BACK-$FT_WHO-$((8+8))\n")
        waitFor("BACK-first-16", in: screen, timeout: 30, "the strip shows the first machine again")
        app.typeKey("k", modifierFlags: .command)
        let overview = app.navigationBars["Fleet Overview"]
        XCTAssertTrue(overview.waitForExistence(timeout: 10), "⌘K opens the fleet overview")
        if overview.exists { overview.buttons["Done"].tap() }
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 10), "closing the overview gives the keyboard back")
        app.typeKey("d", modifierFlags: [.command, .shift])
        let discard = app.buttons["Discard Draft"]
        XCTAssertTrue(discard.waitForExistence(timeout: 10), "⇧⌘D opens Compose Command")
        if discard.exists { discard.tap() }
    }

    /// A newer export of the saved workspace replaces it in one tap, as when
    /// the Mac exports a group the phone already has. The second package
    /// (FT_UI_REIMPORT_PATH, FT_UI_REIMPORT_CODE) is the same workspace with
    /// changed host-trust references, so connection settings change. One
    /// line says so; nothing else is asked. Opened over the live terminal,
    /// the restore ends its sessions first. Cancellation and a successful
    /// replacement both remain offline, including after relaunch, until a
    /// fresh Connect action approves the saved workspace.
    @MainActor
    func test4NewerExportReplacesTheSavedWorkspaceInOneTap() throws {
        let inputs = try inputs()
        let environment = ProcessInfo.processInfo.environment
        guard let path = environment["FT_UI_REIMPORT_PATH"], let code = environment["FT_UI_REIMPORT_CODE"] else {
            throw XCTSkip("Set TEST_RUNNER_FT_UI_REIMPORT_{PATH,CODE} to a newer export of the same workspace")
        }
        var app = launch()
        _ = reopen(app, inputs)
        // Opened from Files or AirDrop over the live terminal: an offline
        // restore ends its sessions first, in one tap that says what it ends.
        func disconnectForRestore() {
            XCUIDevice.shared.system.open(URL(fileURLWithPath: path))
            let disconnect = app.buttons["Disconnect Sessions and Restore"]
            XCTAssertTrue(disconnect.waitForExistence(timeout: 10), "live sessions pause the restore until disconnected")
            XCTAssertTrue(app.staticTexts["Ends the live sessions in “\(inputs.workspace)”."].exists,
                          "one line names the sessions the button ends")
            disconnect.tap()
        }
        disconnectForRestore()
        XCTAssertTrue(app.buttons["Scan Transfer Code QR"].waitForExistence(timeout: 20))
        // Closing restore is not permission to reconnect a detached shell.
        app.navigationBars["Restore"].buttons["Close"].tap()
        // This launch restored its navigation from the bookmark. Ending
        // the sessions clears that destination and returns to saved workspaces.
        XCTAssertTrue(savedWorkspace(app, inputs).waitForExistence(timeout: 20),
                      "cancelling restore must return to the retained saved workspace")
        XCTAssertFalse(app.descendants(matching: .any)["Terminal output"].firstMatch.exists,
                       "cancelling restore must dismiss the detached terminal")
        XCTAssertFalse(chip(app, inputs.machine, "connected").waitForExistence(timeout: 3),
                       "cancelling restore must leave every detached machine offline")
        snapshot("r0-restore-cancelled")

        app.terminate()
        app = launch()
        XCTAssertTrue(app.buttons["Add machines"].waitForExistence(timeout: 20),
                      "a cancelled restore must not revive the last terminal on relaunch")
        XCTAssertFalse(app.descendants(matching: .any)["Terminal output"].firstMatch.exists)
        _ = connect(app, inputs)

        disconnectForRestore()
        pasteSavedCode(code, in: app)

        let replace = app.buttons["Replace"]
        XCTAssertTrue(replace.waitForExistence(timeout: 30), "a newer export of a saved workspace must reach its review")
        let summary = app.staticTexts.matching(NSPredicate(format: "label BEGINSWITH %@",
                                                           "Replaces your saved “\(inputs.workspace)”")).firstMatch
        XCTAssertTrue(summary.exists, "one line says which saved workspace this replaces")
        XCTAssertTrue(summary.label.contains("connections or host keys"), "and that connection settings change: \(summary.label)")
        XCTAssertEqual(app.switches.count, 0, "replacing asks nothing beyond Replace")
        XCTAssertTrue(replace.isEnabled, "Replace is the approval")
        snapshot("r1-replacement-review")
        replace.tap()
        let done = app.buttons["Done"]
        XCTAssertTrue(done.waitForExistence(timeout: 30), "the replacement must publish")
        XCTAssertTrue(app.descendants(matching: .any)["restore.connect_later"].firstMatch.exists)
        snapshot("r2-replaced")
        done.tap()

        XCTAssertTrue(savedWorkspace(app, inputs).waitForExistence(timeout: 20))
        XCTAssertFalse(chip(app, inputs.machine, "connected").waitForExistence(timeout: 3),
                       "Done must not execute imported auto-connect preferences")
        app.terminate()
        app = launch()
        XCTAssertTrue(app.buttons["Add machines"].waitForExistence(timeout: 20),
                      "the replacement's Connect Later gate must survive a relaunch")
        XCTAssertFalse(app.descendants(matching: .any)["Terminal output"].firstMatch.exists)
        let terminal = connect(app, inputs)
        snapshot("r3-reconnected")
        app.typeText("echo AFTER-$((40+2))\n")
        waitFor("AFTER-42", in: terminal, timeout: 30, "the replaced workspace's machine must run commands")

        let list = app.buttons["Add machines"]
        for _ in 0..<2 where !list.exists {
            app.navigationBars.buttons.element(boundBy: 0).tap()
            _ = list.waitForExistence(timeout: 5)
        }
        XCTAssertTrue(savedWorkspace(app, inputs).waitForExistence(timeout: 20), "the replaced workspace must be listed")
        XCTAssertEqual(app.buttons.matching(NSPredicate(format: "identifier BEGINSWITH %@ AND label CONTAINS %@",
                                                        "workspace.open.", inputs.workspace)).count, 1,
                       "the saved workspace is replaced, not added")
    }

    /// A machine switched off Connect with Group on this phone stays out of
    /// its group's background sign-in, also after a relaunch, and still
    /// connects when asked. Use Workspace Default puts it back in the group.
    /// Needs the second machine. Starts and ends on the workspace list, as the
    /// previous test leaves it and the next expects.
    @MainActor
    func test5AMachineOffConnectWithGroupConnectsOnlyWhenAsked() throws {
        let inputs = try inputs()
        guard let second = ProcessInfo.processInfo.environment["FT_UI_SECOND_MACHINE_NAME"] else {
            throw XCTSkip("Set TEST_RUNNER_FT_UI_SECOND_MACHINE_NAME for a package with a second machine")
        }
        var app = launch()
        // Reach machine settings from either the workspace list or a workspace
        // configured to open its initial group at launch.
        if app.buttons["Add machines"].waitForExistence(timeout: 3) {
            app.buttons["Machine settings for \(inputs.workspace)"].tap()
        } else {
            XCTAssertTrue(chip(app, inputs.machine, "connected").waitForExistence(timeout: 60))
            app.navigationBars.buttons.element(boundBy: 0).tap()
        }
        // The machine pager keeps its neighbors' pages in the tree; the one in
        // view is the hittable one.
        func onPage(_ query: XCUIElementQuery) -> XCUIElement? {
            (0..<query.count).map { query.element(boundBy: $0) }.first { $0.isHittable }
        }
        func show(_ machine: String) {
            app.buttons["Machines"].tap()
            let item = app.buttons[machine].firstMatch
            XCTAssertTrue(item.waitForExistence(timeout: 10), "the Machines menu lists \(machine)")
            item.tap()
            let title = app.staticTexts.matching(NSPredicate(format: "label == %@", machine))
            for _ in 0..<20 where onPage(title) == nil { usleep(250_000) }
            XCTAssertNotNil(onPage(title), "\(machine)'s page is in view")
        }
        func groupSwitch() -> XCUIElement? {
            let switches = app.switches.matching(NSPredicate(format: "label == %@", "Connect with Group"))
            for _ in 0..<3 where onPage(switches) == nil { app.swipeUp() }
            return onPage(switches)
        }
        func warmed() -> XCUIElement {
            let states = ["signed in, terminal not open", "connected", "connecting"]
            let predicates = states.map { state in
                let label = "\(second), \(state)"
                return NSPredicate(format: "label == %@ OR label BEGINSWITH %@", label, label + ", ")
            }
            return app.buttons.matching(NSCompoundPredicate(orPredicateWithSubpredicates: predicates)).firstMatch
        }
        func reset() -> XCUIElement { app.buttons["Use Workspace Default (On)"] }
        func openTerminal() {
            let open = app.buttons.matching(NSPredicate(format: "label IN %@", ["Connect", "Open Terminal"]))
            for _ in 0..<3 where onPage(open) == nil { app.swipeDown() }
            onPage(open)?.tap()
            XCTAssertTrue(chip(app, inputs.machine, "connected").waitForExistence(timeout: 60), "the first machine connects")
        }

        show(second)
        let off = try XCTUnwrap(groupSwitch(), "the machine page offers Connect with Group")
        XCTAssertEqual(off.value as? String, "1", "the package's group connects this machine")
        off.coordinate(withNormalizedOffset: CGVector(dx: 0.95, dy: 0.5)).tap()
        XCTAssertTrue(reset().waitForExistence(timeout: 10), "the choice is saved as this phone's own")
        XCTAssertEqual(groupSwitch()?.value as? String, "0")
        snapshot("g1-switched-off")

        // Start a fresh group. Turning off future sign-in keeps any owner
        // that was already connected before this preference changed.
        app.terminate()
        app = launch()
        _ = connect(app, inputs)
        XCTAssertTrue(chip(app, second, "disconnected").waitForExistence(timeout: 10), "the strip lists it disconnected")
        XCTAssertFalse(warmed().waitForExistence(timeout: 20), "a machine switched off stays out of the group's sign-in")
        snapshot("g2-group-without-it")
        // Asked, it connects.
        chip(app, second, "disconnected").tap()
        XCTAssertTrue(chip(app, second, "connected").waitForExistence(timeout: 60),
                      "choosing the machine signs in and opens its terminal in one tap")
        let screen = app.descendants(matching: .any)["Terminal output"].firstMatch
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 30), "its terminal takes the keyboard")
        app.typeText("echo ASKED-$((20+1))\n")
        waitFor("ASKED-21", in: screen, timeout: 30, "the machine connected on request runs commands")
        chip(app, inputs.machine, "connected").tap()
        XCTAssertTrue(app.keyboards.firstMatch.waitForExistence(timeout: 10), "the first machine gets the keyboard back")
        app.typeText("echo HOME-$((30+3))\n")
        waitFor("HOME-33", in: screen, timeout: 30, "the first machine is on screen before the relaunch")

        // The choice holds across a relaunch: the group comes back without it.
        app = launch()
        _ = reopen(app, inputs)
        XCTAssertTrue(chip(app, second, "disconnected").waitForExistence(timeout: 10), "after a relaunch it waits again")
        XCTAssertFalse(warmed().waitForExistence(timeout: 20), "after a relaunch it stays out of the group's sign-in")
        snapshot("g3-relaunched")

        // Use Workspace Default puts it back; the open group signs it in.
        app.navigationBars.buttons.element(boundBy: 0).tap()
        XCTAssertTrue(app.buttons["Machines"].waitForExistence(timeout: 10), "back on the machine pages")
        show(second)
        XCTAssertTrue(reset().waitForExistence(timeout: 10), "the saved choice offers the workspace default")
        reset().tap()
        XCTAssertTrue(reset().waitForNonExistence(timeout: 10), "the phone's own choice is gone")
        XCTAssertEqual(groupSwitch()?.value as? String, "1", "the workspace default is on")
        show(inputs.machine)
        openTerminal()
        XCTAssertTrue(warmed().waitForExistence(timeout: 60), "back in the group, it signs in in the background")
        snapshot("g4-default-again")

        let list = app.buttons["Add machines"]
        for _ in 0..<3 where !list.exists {
            app.navigationBars.buttons.element(boundBy: 0).tap()
            _ = list.waitForExistence(timeout: 5)
        }
        XCTAssertTrue(savedWorkspace(app, inputs).waitForExistence(timeout: 20), "the next test starts on the workspace list")
    }

    /// iOS can end the whole app, not just a connection, before the machine
    /// answers what was typed. The next launch opens a working terminal with
    /// no notice to dismiss (there is nothing the person could do about it),
    /// sends nothing again, and the launch after that is just as quiet.
    @MainActor
    func test5BAKilledLaunchComesBackQuietlyWithoutResendingInput() throws {
        let inputs = try inputs()
        var app = launch()
        // The previous test leaves the workspace list on screen.
        var terminal = connect(app, inputs)
        // A silent read: what is typed next leaves the phone, and the machine
        // answers nothing.
        app.typeText("echo QUIET-$((5*5)); read -s FT_QUIET\n")
        waitFor("QUIET-25", in: terminal, timeout: 30, "the shell is reading")
        app.typeText("unanswered")
        never("unanswered", in: terminal, timeout: 3, "a silent read echoes nothing")
        app.terminate()

        app = launch()
        terminal = reopen(app, inputs)
        let notice = app.descendants(matching: .any)["terminal.input.delivery"]
        app.typeText("echo FRESH-$((6*7))\n")
        waitFor("FRESH-42", in: terminal, timeout: 30, "the new session runs commands at once")
        never("unanswered", in: terminal, "nothing typed before is sent again")
        XCTAssertFalse(notice.exists, "no notice about the earlier launch's input")
        snapshot("k1-quiet")

        // Finish this new shell and wait for joined cleanup before killing
        // the app again. Merely navigating away keeps sessions alive.
        app.typeText("exit\n")
        let newSession = app.buttons["New Session"].firstMatch
        XCTAssertTrue(newSession.waitForExistence(timeout: 30))
        let settled = expectation(for: NSPredicate(format: "enabled == true"), evaluatedWith: newSession)
        XCTAssertEqual(XCTWaiter().wait(for: [settled], timeout: 30), .completed,
                       "New Session is enabled only after the old owner has fully settled")
        var list = app.buttons["Add machines"]
        for _ in 0..<3 where !list.exists {
            app.navigationBars.buttons.element(boundBy: 0).tap()
            _ = list.waitForExistence(timeout: 5)
        }
        XCTAssertTrue(savedWorkspace(app, inputs).waitForExistence(timeout: 20))
        app.terminate()
        app = launch()
        terminal = connect(app, inputs)
        app.typeText("echo AGAIN-$((6*7))\n")
        waitFor("AGAIN-42", in: terminal, timeout: 30, "the launch after runs commands at once")
        XCTAssertFalse(app.descendants(matching: .any)["terminal.input.delivery"].exists,
                       "the earlier record was released, not kept for another launch")

        list = app.buttons["Add machines"]
        for _ in 0..<3 where !list.exists {
            app.navigationBars.buttons.element(boundBy: 0).tap()
            _ = list.waitForExistence(timeout: 5)
        }
        XCTAssertTrue(savedWorkspace(app, inputs).waitForExistence(timeout: 20), "the next test starts on the workspace list")
    }

    /// Stop trusting the server's host key from Keys while connected: the
    /// session ends, the key shows as blocked, and the machine no longer
    /// offers Connect. Runs last: the block stays saved in this simulator.
    @MainActor
    func test6BlockingTheHostKeyEndsTheSessionAndKeepsItBlocked() throws {
        let inputs = try inputs()
        let app = launch()
        // The previous test leaves the workspace list on screen.
        let terminal = connect(app, inputs)
        app.typeText("echo BLOCK-$((40+2))\n")
        waitFor("BLOCK-42", in: terminal, timeout: 30, "the session runs before its host key is blocked")

        let keys = app.buttons["Keys"]
        for _ in 0..<2 where !keys.exists {
            app.navigationBars.buttons.element(boundBy: 0).tap()
            _ = keys.waitForExistence(timeout: 5)
        }
        XCTAssertTrue(keys.exists, "the machine page offers Keys")
        keys.tap()
        let block = app.buttons["Stop Trusting on This Phone"].firstMatch
        for _ in 0..<4 where !block.isHittable { app.swipeUp() }
        XCTAssertTrue(block.waitForExistence(timeout: 10), "Keys lists the host's trusted key")
        // The replacement gives each route its own trust record for the one
        // loopback host and key; Keys shows that host and key once.
        XCTAssertEqual(app.buttons.matching(NSPredicate(format: "label == %@", "Stop Trusting on This Phone")).count, 1,
                       "one row per host and port, each key once")
        snapshot("h1-host-keys")
        // Phone keys and the workspace's keys come before host keys, and a
        // saved block's message is shown first. A list draws only the rows on
        // screen, so bring the host's row back into view before reading it.
        let blockedLabel = app.staticTexts["Blocked on this phone"]
        func showHostKey() {
            for _ in 0..<6 where !block.isHittable && !blockedLabel.isHittable { app.swipeUp() }
        }
        // Every trusted host key the workspace lists is blocked in turn.
        var blocked = 0
        while block.exists, blocked < 4 {
            for _ in 0..<4 where !block.isHittable { app.swipeUp() }
            block.tap()
            let confirm = app.buttons["Stop Trusting and Disconnect"]
            XCTAssertTrue(confirm.waitForExistence(timeout: 10), "blocking asks once, naming what disconnects")
            if blocked == 0 { snapshot("h2-confirm") }
            confirm.tap()
            let saved = app.staticTexts.matching(NSPredicate(format: "label BEGINSWITH %@",
                                                             "This host key is blocked on this phone")).firstMatch
            XCTAssertTrue(saved.waitForExistence(timeout: 30), "the block is saved and reported")
            blocked += 1
            showHostKey()
            _ = blockedLabel.waitForExistence(timeout: 10)
            sleep(1)
        }
        showHostKey()
        XCTAssertTrue(blockedLabel.exists, "the key shows as blocked")
        XCTAssertFalse(block.exists, "no host key is still trusted")
        snapshot("h3-blocked")
        app.navigationBars["SSH Keys"].buttons["Done"].tap()

        let unready = app.staticTexts.matching(NSPredicate(format: "label BEGINSWITH %@",
                                                           "No route to this machine is ready")).firstMatch
        XCTAssertTrue(unready.waitForExistence(timeout: 10), "the machine page says no route is ready")
        XCTAssertFalse(app.buttons["Connect"].exists, "the machine no longer offers Connect")
        XCTAssertFalse(chip(app, inputs.machine, "connected").exists, "the session to the blocked host ended")
        app.buttons["Routes"].firstMatch.tap()
        let why = app.staticTexts["Every host key this route trusts is revoked or blocked on this phone."].firstMatch
        XCTAssertTrue(why.waitForExistence(timeout: 10), "the route says why it cannot connect")
        snapshot("h4-machine-unready")
    }
}
