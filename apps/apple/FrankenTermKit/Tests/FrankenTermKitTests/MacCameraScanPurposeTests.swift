import Foundation
import XCTest
@testable import FrankenTermKit

final class MacCameraScanPurposeTests: XCTestCase {
    // The request produced by the independent portable FTQR receiver fixture.
    let repair = "FTREPAIR1/LNADGDDYEHEYEOEEECENEMETESFTFRFNFSFMFHHDCXIOFLNTGEYAWFWYCPBWAEWMCMPMSKPMDKFWWDTNWPSFHFCXAASTEOSWDKJOJPZCEECFBEGEAEFXETTEADJTKKFEPY"

    func testCameraOnlyReturnsTheExplicitlySelectedRequestType() throws {
        let recipient = try RecipientSession(using: TestCryptography()).request
        let observations = ["FTCODE1:unrelated", "FTQR1/unrelated", repair, recipient.text]
        guard case let .repair(request)? = try MacCameraScanPurpose.repair.select(observations) else {
            return XCTFail("Expected a typed repair request")
        }
        XCTAssertEqual(request.sequences, [4, 5, 6, 9, 10, 13, 15, 16, 17])
        guard case let .recipient(scanned)? = try MacCameraScanPurpose.recipient.select(observations) else {
            return XCTFail("Expected a typed recipient request")
        }
        XCTAssertEqual(scanned, recipient)
        XCTAssertNil(try MacCameraScanPurpose.repair.select([recipient.text, "FTCODE1:ignored"]))
        XCTAssertNil(try MacCameraScanPurpose.recipient.select([repair]))
    }

    func testAmbiguousMalformedOrExcessObservationsFailClosed() throws {
        for (input, reason) in [([repair, repair], RecipientRequestCameraError.multipleRequests),
                                ([repair + "AA"], .invalidRequest),
                                (Array(repeating: "other", count: 8) + [repair], .multipleRequests)] {
            XCTAssertThrowsError(try MacCameraScanPurpose.repair.select(input)) { error in
                XCTAssertEqual(error as? RecipientRequestCameraError, reason)
            }
        }
    }
}
