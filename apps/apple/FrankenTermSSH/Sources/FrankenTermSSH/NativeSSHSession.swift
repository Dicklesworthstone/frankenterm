import Foundation
import Dispatch
import CFrankenTermSSH
#if canImport(Darwin)
import Darwin
#else
import Glibc
#endif

public enum NativeSSHError: Error, Equatable, Sendable, LocalizedError {
    case invalidInput, busy, closed, timedOut, authenticationTimedOut, invalidChallenge
    case jumpConnectionFailed, jumpAuthenticationRequired
    case native(Int32)
    case resolution(Int32), connection(Int32)

    /// The socket itself failed: reset, closed by the peer, or unreadable.
    public var isConnectionFailure: Bool {
        if case let .native(code) = self { return code == FTSSH_IO }
        return false
    }

    /// Only for an optional discovery command, before an SSH shell or a mux
    /// stream exists. These outcomes say nothing about direct shell support.
    package var isDiscoveryChannelFailure: Bool {
        switch self {
        case .timedOut: true
        case .native(let code): code == FTSSH_CHANNEL || code == FTSSH_IO
        default: false
        }
    }

    /// The approved server explicitly refused an unsigned public-key offer.
    /// No signing callback ran. Only this evidence permits another configured
    /// credential to be considered; signed/partial/unknown failures never do.
    public var isCredentialRefused: Bool {
        if case let .native(code) = self { return code == FTSSH_AUTH_REJECTED }
        return false
    }

    /// The address never answered or could not be reached: nothing about
    /// the machine's SSH server, host key or the user's key is known.
    public var isUnreachable: Bool {
        switch self {
        case .timedOut, .resolution, .connection: true
        default: false
        }
    }

    /// The machine's SSH server answered, and another attempt would get the
    /// same answer: its encryption, host key or key policy ended this one. A
    /// reset, a close or a timeout says nothing about the next attempt.
    public var isMachineAnswer: Bool {
        switch self {
        case .invalidChallenge, .jumpAuthenticationRequired: true
        case let .native(code):
            [FTSSH_NEGOTIATION, FTSSH_HOST_REJECTED, FTSSH_AUTH_REJECTED, FTSSH_CHALLENGE, FTSSH_UNSUPPORTED,
             FTSSH_AUTH_FAILED, FTSSH_PASSWORD_FAILED, FTSSH_INTERACTIVE_FAILED].contains(Int(code))
        default: false
        }
    }

    public var errorDescription: String? {
        switch self {
        case .invalidInput: "The connection settings are not valid."
        case .busy: "Another operation is already using this connection."
        case .closed: "The connection is closed."
        case .timedOut: "The machine didn't answer in time."
        case .authenticationTimedOut: "The SSH connection did not finish authentication in time."
        case .invalidChallenge: "The machine asked for authentication this app can't answer."
        case .jumpConnectionFailed: "The jump host could not establish the approved connection. Check its route, key and host trust."
        case .jumpAuthenticationRequired: "Checking this route requires signing in to its jump host. Connect to check the complete route."
        case let .resolution(code): "The machine's name couldn't be looked up (\(String(cString: gai_strerror(code))))."
        case let .connection(code): "The machine couldn't be reached (\(String(cString: strerror(code))))."
        case let .native(code):
            switch Int(code) {
            case FTSSH_IO: "The connection to the machine was lost."
            case FTSSH_NEGOTIATION: "The machine's SSH server offers no encryption this app accepts."
            case FTSSH_HOST_REJECTED: "The machine's host key changed during the connection."
            case FTSSH_AUTH_REJECTED: "The machine didn't accept this key. Add the key's public half to ~/.ssh/authorized_keys on the machine."
            case FTSSH_AUTH_FAILED: "SSH key authentication could not be completed. The server may require an additional authentication method."
            case FTSSH_PASSWORD_FAILED: "The server did not complete password authentication. Check the password; the account may require a password change or another authentication method."
            case FTSSH_INTERACTIVE_FAILED: "The server did not complete keyboard-interactive authentication. Check the responses and the account's authentication requirements."
            case FTSSH_AUTH_TIMEOUT: "The SSH connection did not finish authentication in time."
            case FTSSH_CLOSED: "The machine closed the connection."
            case FTSSH_UNSUPPORTED: "The machine requires an SSH feature this app doesn't support."
            default: "The SSH connection failed (code \(code))."
            }
        }
    }
}

/// Public evidence from this exact completed exchange, not a trust decision.
public struct NativeSSHPeer: Sendable, Equatable {
    public let transportID: UUID
    public let endpoint: NativeSSHEndpoint?
    public let hostKey: Data
    public let keyExchange: String, hostSignature: String
    public let outboundCipher: String, inboundCipher: String
    public let outboundMAC: String, inboundMAC: String
    public let outboundCompression: String, inboundCompression: String
}

public struct NativeSSHIdentity: Sendable, Equatable {
    public let user: String, publicKey: Data
    /// Exact request algorithms already narrowed to this identity. Nil keeps
    /// the existing native defaults; an empty or unsupported list is refused.
    public let acceptedAlgorithms: [String]?
    public init(user: String, publicKey: Data, acceptedAlgorithms: [String]? = nil) throws {
        guard !user.isEmpty, user.utf8.count <= 256,
              !user.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              (1...Int(FTSSH_PUBLIC_KEY_CAPACITY)).contains(publicKey.count) else { throw NativeSSHError.invalidInput }
        if let acceptedAlgorithms {
            let qualified = Set(NativeSSHSession.supportedPublicKeySignatureAlgorithms)
            guard !acceptedAlgorithms.isEmpty, acceptedAlgorithms.count <= qualified.count,
                  Set(acceptedAlgorithms).count == acceptedAlgorithms.count,
                  acceptedAlgorithms.allSatisfy(qualified.contains),
                  NativeSSHSession.supportsPublicKeyAlgorithmPolicy else { throw NativeSSHError.invalidInput }
        }
        self.user = user; self.publicKey = publicKey; self.acceptedAlgorithms = acceptedAlgorithms
    }
}

/// A completed public-key attempt, including whether the server required and
/// completed its explicitly permitted keyboard-interactive continuation.
public struct NativeSSHPublicKeyAuthenticationResult: Sendable, Equatable {
    public let peer: NativeSSHPeer
    public let usedKeyboardInteractive: Bool
}

/// Constructed only from the driver's verified user-authentication preimage.
/// The existing workspace signer should reconstruct its own typed challenge and
/// require equality with signedData before returning its SSH signature blob.
public struct NativeSSHChallenge: Sendable {
    public let transportID: UUID, sessionIdentifier: Data
    public let identity: NativeSSHIdentity, publicKeyAlgorithm: String, algorithm: String, signedData: Data

    init(bytes: Data, transportID: UUID, identity: NativeSSHIdentity) throws {
        guard bytes.count <= Int(FTSSH_CHALLENGE_CAPACITY) else { throw NativeSSHError.invalidChallenge }
        var offset = 0
        func field() throws -> Data {
            guard bytes.count - offset >= 4 else { throw NativeSSHError.invalidChallenge }
            let count = bytes[offset..<offset + 4].reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
            offset += 4
            guard count <= bytes.count - offset else { throw NativeSSHError.invalidChallenge }
            let value = bytes.subdata(in: offset..<offset + Int(count)); offset += Int(count)
            return value
        }
        let session = try field()
        guard [32, 48, 64].contains(session.count), offset < bytes.count, bytes[offset] == 50 else {
            throw NativeSSHError.invalidChallenge
        }
        offset += 1
        guard try field() == Data(identity.user.utf8), try field() == Data("ssh-connection".utf8),
              try field() == Data("publickey".utf8), offset < bytes.count, bytes[offset] == 1 else {
            throw NativeSSHError.invalidChallenge
        }
        offset += 1
        let algorithmBytes = try field()
        guard identity.publicKey.count >= 4 else { throw NativeSSHError.invalidChallenge }
        let keyAlgorithmLength = identity.publicKey.prefix(4).reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
        guard (1...64).contains(keyAlgorithmLength), keyAlgorithmLength <= identity.publicKey.count - 4,
              let keyAlgorithm = String(data: identity.publicKey.subdata(in: 4..<4 + Int(keyAlgorithmLength)), encoding: .ascii) else {
            throw NativeSSHError.invalidChallenge
        }
        let certificateSuffix = "-cert-v01@openssh.com"
        let certificate = keyAlgorithm.hasSuffix(certificateSuffix)
        let subjectAlgorithm = certificate ? String(keyAlgorithm.dropLast(certificateSuffix.count)) : keyAlgorithm
        let permittedAlgorithms: [String]
        if subjectAlgorithm == "ssh-rsa" {
            permittedAlgorithms = ["rsa-sha2-256", "rsa-sha2-512"].map { $0 + (certificate ? certificateSuffix : "") }
        } else if ["ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521"].contains(subjectAlgorithm) {
            permittedAlgorithms = [keyAlgorithm]
        } else {
            throw NativeSSHError.invalidChallenge
        }
        guard let algorithm = String(data: algorithmBytes, encoding: .ascii), permittedAlgorithms.contains(algorithm),
              identity.acceptedAlgorithms?.contains(algorithm) ?? true,
              try field() == identity.publicKey, offset == bytes.count else { throw NativeSSHError.invalidChallenge }
        self.transportID = transportID; sessionIdentifier = session
        self.identity = identity; publicKeyAlgorithm = subjectAlgorithm; self.algorithm = algorithm; signedData = bytes
    }
}

/// The application supplies endpoint/revision/host-pin and algorithm policy and
/// the protected signing broker. There is no default trust policy or key loader.
/// Calls must cooperate with cancellation; cancel must interrupt a native prompt.
/// A cancelled callback retains its owner until it settles, but cannot revive SSH.
public protocol NativeSSHAuthentication: Sendable {
    func identity(for peer: NativeSSHPeer) async throws -> NativeSSHIdentity
    func signature(for challenge: NativeSSHChallenge, peer: NativeSSHPeer) async throws -> Data
    /// Rechecks time-sensitive policy after identity selection, before the
    /// unsigned offer and signature admission, and after the server completes
    /// login. Established channels use validate instead.
    func validateForAuthentication(peer: NativeSSHPeer, identity: NativeSSHIdentity) async throws
    func validate(peer: NativeSSHPeer, identity: NativeSSHIdentity) async throws
    func cancel(transportID: UUID)
}

public extension NativeSSHAuthentication {
    func validateForAuthentication(peer: NativeSSHPeer, identity: NativeSSHIdentity) async throws {
        try await validate(peer: peer, identity: identity)
    }
}

/// A selected account is public policy, never a password or a synthetic key.
public struct NativeSSHPasswordAccount: Sendable, Equatable {
    public let user: String
    public init(user: String) throws {
        guard !user.isEmpty, user.utf8.count <= 256,
              !user.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw NativeSSHError.invalidInput
        }
        self.user = user
    }
}

/// A foreground password prompt belongs to one verified exchange and attempt.
/// account(for:) must verify the exact peer and imported password policy before
/// returning. The driver asks for a secret only after the server advertises the
/// SSH password method. Keyboard-interactive and password changes are separate.
/// Implementations must retire pending prompts on cancel and must not persist
/// the response. validate is called before and after prompting and while live.
public protocol NativeSSHPasswordAuthentication: Sendable {
    func account(for peer: NativeSSHPeer) async throws -> NativeSSHPasswordAccount
    func password(for account: NativeSSHPasswordAccount, peer: NativeSSHPeer) async throws -> Data
    func validate(peer: NativeSSHPeer, account: NativeSSHPasswordAccount) async throws
    func cancel(transportID: UUID)
}

/// Public account policy for one independently verified SSH exchange.
public struct NativeSSHInteractiveAccount: Sendable, Equatable {
    public let user: String
    public init(user: String) throws {
        guard !user.isEmpty, user.utf8.count <= 256,
              !user.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw NativeSSHError.invalidInput
        }
        self.user = user
    }
}

public struct NativeSSHInteractivePrompt: Sendable, Equatable, CustomStringConvertible, CustomDebugStringConvertible {
    /// Untrusted server text, suitable for a bounded native prompt, never a
    /// terminal escape stream or authority to change the selected account.
    public let text: String
    public let echo: Bool
    public var description: String { "NativeSSHInteractivePrompt([redacted])" }
    public var debugDescription: String { description }
}

/// Copied from the exact worker-owned exchange. The round is monotonically
/// increasing within this transport; responses cannot answer an older round.
public struct NativeSSHInteractiveChallenge: Sendable, Equatable, CustomStringConvertible, CustomDebugStringConvertible {
    public let transportID: UUID, round: UInt32
    public let account: NativeSSHInteractiveAccount
    public let name: String, instruction: String
    public let prompts: [NativeSSHInteractivePrompt]
    public var description: String { "NativeSSHInteractiveChallenge([redacted])" }
    public var debugDescription: String { description }

    init(bytes: Data, round: UInt32, transportID: UUID, account: NativeSSHInteractiveAccount) throws {
        guard (1...UInt32(FTSSH_INTERACTIVE_ROUND_CAPACITY)).contains(round),
              bytes.count <= Int(FTSSH_INTERACTIVE_CHALLENGE_CAPACITY) else { throw NativeSSHError.invalidChallenge }
        var offset = 0
        func count() throws -> Int {
            guard bytes.count - offset >= 4 else { throw NativeSSHError.invalidChallenge }
            let value = bytes[offset..<offset + 4].reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
            offset += 4
            return Int(value)
        }
        func text(limit: Int) throws -> String {
            let length = try count()
            guard length <= limit, length <= bytes.count - offset else { throw NativeSSHError.invalidChallenge }
            let value = bytes.subdata(in: offset..<offset + length); offset += length
            guard !value.contains(0), let result = String(data: value, encoding: .utf8) else {
                throw NativeSSHError.invalidChallenge
            }
            return result
        }
        let name = try text(limit: Int(FTSSH_INTERACTIVE_TITLE_CAPACITY))
        let instruction = try text(limit: Int(FTSSH_INTERACTIVE_INSTRUCTION_CAPACITY))
        let number = try count()
        guard number <= Int(FTSSH_INTERACTIVE_PROMPT_CAPACITY) else { throw NativeSSHError.invalidChallenge }
        var prompts: [NativeSSHInteractivePrompt] = []
        for _ in 0..<number {
            guard offset < bytes.count, bytes[offset] <= 1 else { throw NativeSSHError.invalidChallenge }
            let echo = bytes[offset] == 1; offset += 1
            prompts.append(try .init(text: text(limit: Int(FTSSH_INTERACTIVE_PROMPT_TEXT_CAPACITY)), echo: echo))
        }
        guard offset == bytes.count else { throw NativeSSHError.invalidChallenge }
        self.transportID = transportID; self.round = round; self.account = account
        self.name = name; self.instruction = instruction; self.prompts = prompts
    }

    /// This packet is used once, copied by C, and cleared by its Swift owner.
    /// Empty responses are valid; a missing or extra response is not.
    func encodedResponses(_ responses: [Data]) throws -> Data {
        guard responses.count == prompts.count,
              responses.allSatisfy({ $0.count <= Int(FTSSH_INTERACTIVE_RESPONSE_CAPACITY) && !$0.contains(0)
                  && String(data: $0, encoding: .utf8) != nil }) else {
            throw NativeSSHError.invalidInput
        }
        var result = Data()
        func appendCount(_ count: Int) {
            let value = UInt32(count)
            result.append(contentsOf: [UInt8(truncatingIfNeeded: value >> 24), UInt8(truncatingIfNeeded: value >> 16),
                                      UInt8(truncatingIfNeeded: value >> 8), UInt8(truncatingIfNeeded: value)])
        }
        appendCount(responses.count)
        for response in responses { appendCount(response.count); result.append(response) }
        guard result.count <= Int(FTSSH_INTERACTIVE_ENCODED_RESPONSES_CAPACITY) else { throw NativeSSHError.invalidInput }
        return result
    }
}

/// The application verifies the exact peer, route and foreground authority
/// before selecting an account or presenting server prompts. Responses remain
/// attempt-local; cancellation must retire a pending prompt and settle its call.
/// The driver repeats validation before accepting every delayed response and
/// before publishing the authenticated connection.
public protocol NativeSSHInteractiveAuthentication: Sendable {
    func account(for peer: NativeSSHPeer) async throws -> NativeSSHInteractiveAccount
    func responses(for challenge: NativeSSHInteractiveChallenge, peer: NativeSSHPeer) async throws -> [Data]
    func validate(peer: NativeSSHPeer, account: NativeSSHInteractiveAccount) async throws
    func cancel(transportID: UUID)
}

public struct NativeSSHGeometry: Sendable, Equatable {
    public let columns: UInt32, rows: UInt32, pixelWidth: UInt32, pixelHeight: UInt32
    public init(columns: UInt32, rows: UInt32, pixelWidth: UInt32 = 0, pixelHeight: UInt32 = 0) throws {
        guard (1...512).contains(columns), (1...512).contains(rows), columns * rows <= 65536,
              pixelWidth <= 65535, pixelHeight <= 65535 else { throw NativeSSHError.invalidInput }
        self.columns = columns; self.rows = rows; self.pixelWidth = pixelWidth; self.pixelHeight = pixelHeight
    }
}

public struct NativeSSHAccounting: Sendable, Equatable {
    public let allocatedBytes: Int, peakAllocatedBytes: Int, pendingWriteBytes: Int
    public let locallyAcceptedBytes: UInt64, channelAcceptedBytes: UInt64
    public let terminalError: Int32
    /// Bytes read from the server, including replies to keepalive probes.
    public let receivedBytes: UInt64
}

public enum NativeSSHWriteAdmission: Sendable, Equatable { case accepted(Int), wouldBlock }
/// The result of one liveness probe. Deferred means there is no completed
/// local handoff receipt: admission may be held back or owned ciphertext may
/// still be draining. Retry to settle the same pending probe. Unavailable
/// means this platform cannot supply the socket-queue admission information.
public enum NativeSSHKeepalive: Sendable, Equatable { case sent, deferred, unavailable }
/// Negotiation is chosen from current trust for each distinct jump/destination
/// peer. It never substitutes for certificate or pin verification after KEX.
public enum NativeSSHHostKeyPolicy: Sendable, Equatable {
    case rawKeys, certificates, certificatesAndRawKeys

    /// Negotiated signature names differ from the public-key blob family for
    /// RSA. Keep both SHA-2 variants explicit, including certificate offers.
    public var algorithms: [String] {
        let raw = ["ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521",
                   "rsa-sha2-512", "rsa-sha2-256"]
        let certificates = raw.map { $0 + "-cert-v01@openssh.com" }
        switch self {
        case .rawKeys: return raw
        case .certificates: return certificates
        case .certificatesAndRawKeys: return certificates + raw
        }
    }
}
public enum NativeSSHRemoteExit: Sendable, Equatable {
    case exitStatus(UInt32)
    case signal(String)
}
public struct NativeSSHCompletion: Sendable, Equatable {
    /// A zero getter result in libssh2 cannot establish that a status was sent.
    /// Both absent status and reported zero therefore remain nil here.
    public let remoteExit: NativeSSHRemoteExit?
    /// False means drained output EOF followed by expiry of the bounded wait.
    public let channelClosed: Bool
}
public struct NativeSSHServiceEvent: Sendable {
    /// At most 16 KiB; consume through the canonical terminal before asking again.
    public let output: Data
    public let endOfOutput: Bool
    public let completion: NativeSSHCompletion?
    /// A readiness interval expired without discarding channel state or queued
    /// bytes. An idle terminal is not a dead connection. Keepalive/failure policy
    /// belongs to the session owner, which can explicitly close the connection.
    public let waitExpired: Bool
    /// Local window-change completion only; ordinary SSH has no geometry ACK.
    public let resized: NativeSSHGeometry?
    public let accounting: NativeSSHAccounting
}

/// Issued only by the live channel owner. Other targets in this package may
/// drive that channel without exposing a reusable raw-I/O capability to apps.
package struct NativeSSHDriver: Equatable, Sendable {
    fileprivate let id = UUID()
}

public enum NativeSFTPFileKind: Equatable, Sendable {
    case regularFile, directory, symbolicLink, other, unknown
}

public enum NativeSFTPFileMode: Equatable, Sendable {
    case read, createExclusive
}

/// Public metadata returned by the server. Missing attributes stay unknown;
/// they are not inferred from a filename, a displayed listing, or local time.
public struct NativeSFTPFileAttributes: Equatable, Sendable {
    public let size: UInt64?
    public let permissions: UInt32?
    public let modificationTime: UInt64?
    public var kind: NativeSFTPFileKind {
        guard let permissions else { return .unknown }
        switch permissions & 0o170000 {
        case 0o100000: return .regularFile
        case 0o040000: return .directory
        case 0o120000: return .symbolicLink
        case 0: return .unknown
        default: return .other
        }
    }
    public init(size: UInt64?, permissions: UInt32?, modificationTime: UInt64?) {
        self.size = size; self.permissions = permissions; self.modificationTime = modificationTime
    }
    fileprivate init(_ value: ftssh_sftp_attributes) {
        size = value.flags & UInt32(FTSSH_SFTP_ATTR_SIZE) != 0 ? value.size : nil
        permissions = value.flags & UInt32(FTSSH_SFTP_ATTR_PERMISSIONS) != 0 ? value.permissions : nil
        modificationTime = value.flags & UInt32(FTSSH_SFTP_ATTR_MODIFICATION_TIME) != 0 ? value.modification_time : nil
    }
}

public struct NativeSFTPDirectoryEntry: Equatable, Sendable, Identifiable {
    public let name: String
    public let attributes: NativeSFTPFileAttributes
    /// Remote filenames are byte identities. Canonically equivalent Unicode
    /// spellings can name different files and must not collapse in a native list.
    public var id: Data { Data(name.utf8) }
    public init(name: String, attributes: NativeSFTPFileAttributes) {
        self.name = name; self.attributes = attributes
    }
}

public struct NativeSFTPDirectoryListing: Equatable, Sendable {
    public let path: String
    public let entries: [NativeSFTPDirectoryEntry]
    /// True only after observing an additional admissible entry beyond a bound.
    public let isTruncated: Bool
    public init(path: String, entries: [NativeSFTPDirectoryEntry], isTruncated: Bool) {
        self.path = path; self.entries = entries; self.isTruncated = isTruncated
    }

    public static func isCanonicalPath(_ path: String) -> Bool {
        // A slash next to a combining mark may be part of one Swift Character.
        // SFTP separates path components at the literal ASCII byte.
        let bytes = path.utf8
        guard bytes.first == 47, bytes.count <= Int(FTSSH_SFTP_PATH_CAPACITY),
              !bytes.contains(0) else { return false }
        return bytes.count == 1 || bytes.dropFirst().split(separator: 47, omittingEmptySubsequences: false)
            .allSatisfy { !$0.isEmpty && !$0.elementsEqual(".".utf8) && !$0.elementsEqual("..".utf8) }
    }
}

public enum NativeSFTPError: Error, Equatable, Sendable, LocalizedError,
    CustomStringConvertible, CustomDebugStringConvertible {
    case invalidPath, invalidLimit, unsupportedFile, malformedResponse
    case server(status: UInt32), directoryUnavailable(status: UInt32)

    /// The native owner consumed a refusal before opening a directory handle.
    public var isDirectoryLookupRefusal: Bool {
        if case .directoryUnavailable = self { return true }
        return false
    }

    public var description: String {
        switch self {
        case .invalidPath: return "The remote path is empty, invalid, or too long."
        case .invalidLimit: return "The requested file operation exceeds this build's transfer limits."
        case .unsupportedFile: return "Only a regular file with verified server metadata can be transferred."
        case .malformedResponse: return "The file server returned an invalid or unsupported response."
        case .server(status: 2): return "The remote file or directory was not found."
        case .server(status: 3): return "The file server denied permission for this operation."
        case .server(status: 8): return "The file server does not support this operation."
        case .server(status: 11): return "A file already exists at the selected destination."
        case .server: return "The file server refused this operation. An existing file is never overwritten."
        case .directoryUnavailable(status: 2), .directoryUnavailable(status: 10):
            return "The remote directory was not found."
        case .directoryUnavailable(status: 3): return "The file server denied access to the remote directory."
        case .directoryUnavailable(status: 19): return "The remote path is not a directory."
        case .directoryUnavailable: return "The file server could not open the remote directory."
        }
    }
    public var errorDescription: String? { description }
    public var debugDescription: String { "NativeSFTPError" }
}

/// A single actor owns one libssh2 session/channel. Ordinary network progress
/// uses dispatch readiness. Keyboard-interactive temporarily transfers native
/// ownership to a bounded worker so its synchronous callback can await the UI.
/// No call returns a libssh2 pointer. Authentication, shell creation and service
/// requests have finite monotonic deadlines. Hidden panes retain this owner.
public actor NativeSSHSession {
    public nonisolated static let maximumWriteBytes = Int(FTSSH_WRITE_CAPACITY)
    public nonisolated static var supportsSFTP: Bool { ftssh_supports_sftp() != 0 }
    /// True only when the linked backend exposes its verified signed-key
    /// partial-success evidence. Method advertisements alone are insufficient.
    public nonisolated static var supportsPublicKeyInteractive: Bool {
        ftssh_supports_publickey_interactive() != 0
    }
    /// The complete supported host-certificate KEX profile is available only
    /// with the source-verified, versioned backend extension.
    public nonisolated static var supportsHostCertificates: Bool {
        ftssh_supports_host_certificates() != 0
    }
    public nonisolated static var supportsHostAlgorithmPolicy: Bool {
        ftssh_supports_host_algorithm_policy() == 1
    }
    public nonisolated static var supportsTransportAlgorithmPolicy: Bool {
        ftssh_supports_transport_algorithm_policy() == 1
    }
    public nonisolated static var supportsPublicKeyAlgorithmPolicy: Bool {
        ftssh_supports_publickey_algorithm_policy() == 1
    }
    public nonisolated static let supportedPublicKeySignatureAlgorithms = [
        "ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521",
        "rsa-sha2-512", "rsa-sha2-256",
        "ssh-ed25519-cert-v01@openssh.com", "ecdsa-sha2-nistp256-cert-v01@openssh.com",
        "ecdsa-sha2-nistp384-cert-v01@openssh.com", "ecdsa-sha2-nistp521-cert-v01@openssh.com",
        "rsa-sha2-512-cert-v01@openssh.com", "rsa-sha2-256-cert-v01@openssh.com"
    ]
    /// The existing qualified defaults, in preference order. A workspace may
    /// narrow or reorder these lists, but cannot add another transport profile.
    public nonisolated static let supportedKeyExchangeAlgorithms = [
        "curve25519-sha256", "curve25519-sha256@libssh.org", "ecdh-sha2-nistp256",
        "ecdh-sha2-nistp384", "ecdh-sha2-nistp521"
    ]
    public nonisolated static let supportedCiphers = ["aes256-ctr", "aes128-ctr"]
    public nonisolated static let supportedMACs = [
        "hmac-sha2-256-etm@openssh.com", "hmac-sha2-512-etm@openssh.com"
    ]
    public nonisolated let transportID: UUID
    /// This session creates at most one shell/command or dedicated SFTP channel.
    /// A replacement connection always gets a new channel identity.
    public nonisolated let channelID = UUID()
    public nonisolated let endpoint: NativeSSHEndpoint?
    private enum Phase { case fresh, authenticating, authenticated, opening, live, sftp, closed }
    private let native: NativeHandle
    private var phase = Phase.fresh
    private var operation: UUID?
    private var waiter: SocketReadiness?
    private var shutdown: Task<Void, Never>?
    private var authentication: (any NativeSSHAuthentication)?
    private var passwordAuthentication: (any NativeSSHPasswordAuthentication)?
    private var interactiveAuthentication: (any NativeSSHInteractiveAuthentication)?
    private var interactiveSettlement: Task<Int32, Never>?
    private enum ForwardingWitness: Sendable {
        case publicKey(any NativeSSHAuthentication, NativeSSHPeer, NativeSSHIdentity)
        case password(any NativeSSHPasswordAuthentication, NativeSSHPeer, NativeSSHPasswordAccount)
        case interactive(any NativeSSHInteractiveAuthentication, NativeSSHPeer, NativeSSHInteractiveAccount)
        case publicKeyAndInteractive(any NativeSSHAuthentication, NativeSSHIdentity,
            any NativeSSHInteractiveAuthentication, NativeSSHInteractiveAccount, NativeSSHPeer)

        func validate() async throws {
            switch self {
            case let .publicKey(authority, peer, identity): try await authority.validate(peer: peer, identity: identity)
            case let .password(authority, peer, account): try await authority.validate(peer: peer, account: account)
            case let .interactive(authority, peer, account): try await authority.validate(peer: peer, account: account)
            case let .publicKeyAndInteractive(key, identity, interactive, account, peer):
                try await key.validate(peer: peer, identity: identity)
                try await interactive.validate(peer: peer, account: account)
            }
        }
        func validateForAuthentication() async throws {
            switch self {
            case let .publicKey(authority, peer, identity): try await authority.validateForAuthentication(peer: peer, identity: identity)
            case let .publicKeyAndInteractive(key, identity, interactive, account, peer):
                try await interactive.validate(peer: peer, account: account)
                try await key.validateForAuthentication(peer: peer, identity: identity)
            case .password, .interactive: try await validate()
            }
        }
        func cancel() {
            switch self {
            case let .publicKey(authority, peer, _): authority.cancel(transportID: peer.transportID)
            case let .password(authority, peer, _): authority.cancel(transportID: peer.transportID)
            case let .interactive(authority, peer, _): authority.cancel(transportID: peer.transportID)
            case let .publicKeyAndInteractive(key, _, interactive, _, peer):
                key.cancel(transportID: peer.transportID)
                interactive.cancel(transportID: peer.transportID)
            }
        }
    }
    private var forwardingWitnesses: [ForwardingWitness] = []
    private var authorization: ForwardingWitness?
    private var requestedResize: NativeSSHGeometry?
    private var outputEnded = false
    private var completionDeadline: ContinuousClock.Instant?
    private var observedRemoteExit: NativeSSHRemoteExit?
    private var completion: NativeSSHCompletion?
    private var driver: NativeSSHDriver?
    private var sftpFileMode: NativeSFTPFileMode?
    private var legacyChannelID: UUID?
    private enum ChannelAuthorization {
        case legacy(UUID?)
        case driver(NativeSSHDriver)
    }
    private var channelDriven = false, serviceWakePending = false

    /// On success consumes the already-connected descriptor. On failure the caller
    /// must close it. DNS/connect are deliberately owned by the endpoint connector.
    public init(connectedDescriptor: Int32, transportID: UUID = UUID(), endpoint: NativeSSHEndpoint? = nil,
                maximumNativeBytes: Int = 2 * 1024 * 1024) throws {
        var handle: OpaquePointer?
        let result = ftssh_create(connectedDescriptor, maximumNativeBytes, &handle)
        guard result == FTSSH_OK, let handle else { throw NativeSSHError.native(result) }
        native = NativeHandle(handle); self.transportID = transportID; self.endpoint = endpoint
    }

    private init(native: NativeHandle, endpoint: NativeSSHEndpoint, witnesses: [ForwardingWitness]) {
        self.native = native; self.endpoint = endpoint; transportID = UUID()
        forwardingWitnesses = witnesses
    }

    /// Creates an independently authenticated SSH transport inside this exact
    /// approved hop. Success consumes this outer owner; only the returned actor
    /// can drive either library session. There is no transit PTY, exec, socket
    /// listener or shared forwarding transport. At most three transit sessions
    /// belong to the returned chain; every ancestor retains its own authority.
    public func forward(to endpoint: NativeSSHEndpoint, timeout: Duration = .seconds(15),
                        maximumNativeBytes: Int = 2 * 1024 * 1024) async throws -> NativeSSHSession {
        let deadline = try deadline(timeout)
        guard phase == .authenticated, operation == nil,
              let authority = authorization else {
            throw phase == .closed ? NativeSSHError.closed : .busy
        }
        guard forwardingWitnesses.count < Int(FTSSH_MAX_JUMP_HOPS) else { throw NativeSSHError.native(Int32(FTSSH_UNSUPPORTED)) }
        guard (65536...4 * 1024 * 1024).contains(maximumNativeBytes) else { throw NativeSSHError.invalidInput }
        try Task.checkCancellation()
        let token = UUID(); operation = token; phase = .opening
        let timer = expiry(deadline, operation: token)
        defer { timer.cancel(); if operation == token { operation = nil } }
        do {
            return try await withTaskCancellationHandler {
                try await validateForwardingPath()
                try await authority.validate()
                try current(token, deadline)
                try requireOK(endpoint.host.withCString {
                    ftssh_begin_forward(native.pointer, $0, endpoint.host.utf8.count, endpoint.port)
                })
                while true {
                    try current(token, deadline)
                    let result = ftssh_forward_step(native.pointer)
                    if result == FTSSH_OK { break }
                    try requireAgain(result)
                    try await ready(directions: ftssh_directions(native.pointer), deadline: deadline)
                }
                try await validateForwardingPath()
                try await authority.validate()
                try current(token, deadline)
                let transferred = try native.forwarded(maximumNativeBytes: maximumNativeBytes)
                // No suspension point after native ownership moves. Closing
                // this consumed actor must never cancel the child's hop grant.
                let child = NativeSSHSession(native: transferred, endpoint: endpoint,
                    witnesses: forwardingWitnesses + [authority])
                forwardingWitnesses.removeAll()
                authentication = nil; passwordAuthentication = nil; interactiveAuthentication = nil; authorization = nil
                phase = .closed; operation = nil
                return child
            } onCancel: { [weak self] in Task { await self?.close() } }
        } catch {
            await close()
            if Task.isCancelled { throw CancellationError() }
            throw error
        }
    }

    /// The live workspace owner repeats this along with destination policy.
    /// Reimport, host/credential revocation and foreground loss at the hop
    /// invalidate the dependent connection even after both logins succeeded.
    public func validateForwardingPath() async throws {
        try Task.checkCancellation()
        guard phase != .closed else { throw NativeSSHError.closed }
        for witness in forwardingWitnesses {
            try await witness.validate()
            try Task.checkCancellation()
            guard phase != .closed else { throw NativeSSHError.closed }
        }
    }

    /// Must run before any authentication or host-probe handshake. A new
    /// forwarded child has its own fresh policy; its parent is unaffected.
    public func setHostKeyPolicy(_ policy: NativeSSHHostKeyPolicy, allowedAlgorithms: [String]? = nil) throws {
        try Task.checkCancellation()
        guard phase == .fresh, operation == nil else { throw NativeSSHError.invalidInput }
        if let allowedAlgorithms {
            let qualified = Set(policy.algorithms)
            guard !allowedAlgorithms.isEmpty, allowedAlgorithms.count <= qualified.count,
                  Set(allowedAlgorithms).count == allowedAlgorithms.count,
                  allowedAlgorithms.allSatisfy({ qualified.contains($0) }) else { throw NativeSSHError.invalidInput }
            let bytes = Data(allowedAlgorithms.joined(separator: ",").utf8)
            try bytes.withUnsafeBytes {
                try requireOK(ftssh_set_host_key_algorithms(native.pointer,
                    $0.bindMemory(to: UInt8.self).baseAddress, $0.count))
            }
            return
        }
        let value: Int32
        switch policy {
        case .rawKeys: value = Int32(FTSSH_HOST_RAW)
        case .certificates: value = Int32(FTSSH_HOST_CERTIFICATE)
        case .certificatesAndRawKeys: value = Int32(FTSSH_HOST_MIXED)
        }
        try requireOK(ftssh_set_host_key_policy(native.pointer, value))
    }

    /// Install all transport restrictions before this exact session's first
    /// handshake. Cipher and MAC order applies independently in both directions;
    /// callers must verify the actual five negotiated names in NativeSSHPeer.
    /// A forwarded child has its own fresh policy. A rejected list never changes
    /// another list, and cannot expand the existing qualified native profile.
    public func setTransportAlgorithms(keyExchangeAlgorithms: [String], ciphers: [String], macs: [String]) throws {
        try Task.checkCancellation()
        guard phase == .fresh, operation == nil else { throw NativeSSHError.invalidInput }
        func encoded(_ values: [String], qualified: [String]) throws -> Data {
            guard !values.isEmpty, values.count <= qualified.count,
                  Set(values).count == values.count,
                  values.allSatisfy({ qualified.contains($0) }) else { throw NativeSSHError.invalidInput }
            return Data(values.joined(separator: ",").utf8)
        }
        let exchange = try encoded(keyExchangeAlgorithms, qualified: Self.supportedKeyExchangeAlgorithms)
        let encryption = try encoded(ciphers, qualified: Self.supportedCiphers)
        let authentication = try encoded(macs, qualified: Self.supportedMACs)
        try exchange.withUnsafeBytes { exchange in
            try encryption.withUnsafeBytes { encryption in
                try authentication.withUnsafeBytes { authentication in
                    try requireOK(ftssh_set_transport_algorithms(native.pointer,
                        exchange.bindMemory(to: UInt8.self).baseAddress, exchange.count,
                        encryption.bindMemory(to: UInt8.self).baseAddress, encryption.count,
                        authentication.bindMemory(to: UInt8.self).baseAddress, authentication.count))
                }
            }
        }
    }

    public func authenticate(using authority: any NativeSSHAuthentication, timeout: Duration = .seconds(60)) async throws -> NativeSSHPeer {
        try await authenticatePublicKey(using: authority, continuation: nil, timeout: timeout).peer
    }

    /// One finite attempt on one approved peer/account. A signed-key partial
    /// success naming keyboard-interactive is the only continuation authority;
    /// a rejected key, unsigned probe or method list can never start its UI.
    /// The interactive provider is untouched if the key completes the login.
    public func authenticate(using authority: any NativeSSHAuthentication,
                             continuingWithInteractive interactive: any NativeSSHInteractiveAuthentication,
                             timeout: Duration = .seconds(60)) async throws -> NativeSSHPublicKeyAuthenticationResult {
        guard Self.supportsPublicKeyInteractive else { throw NativeSSHError.native(Int32(FTSSH_UNSUPPORTED)) }
        return try await authenticatePublicKey(using: authority, continuation: interactive, timeout: timeout)
    }

    private func authenticatePublicKey(using authority: any NativeSSHAuthentication,
                                      continuation: (any NativeSSHInteractiveAuthentication)?,
                                      timeout: Duration) async throws -> NativeSSHPublicKeyAuthenticationResult {
        let deadline = try deadline(timeout)
        guard phase == .fresh, operation == nil else { throw phase == .closed ? NativeSSHError.closed : .busy }
        try Task.checkCancellation()
        let token = UUID(); operation = token; phase = .authenticating; authentication = authority
        let transportID = self.transportID
        let timer = expiry(deadline, operation: token)
        defer { timer.cancel(); if operation == token { operation = nil } }
        do {
            return try await withTaskCancellationHandler {
                try await validateForwardingPath()
                while true {
                    try current(token, deadline)
                    let result = ftssh_handshake(native.pointer)
                    if result == FTSSH_OK { break }
                    try requireAgain(result)
                    try await ready(directions: ftssh_directions(native.pointer), deadline: deadline)
                }
                let found = try copyPeer()
                try await validateForwardingPath()
                try current(token, deadline)
                let selected = try await authority.identity(for: found)
                try await validateForwardingPath()
                // Identity selection and hop validation can suspend while a
                // workspace is replaced. Recheck the exact selected route
                // policy before publishing even its unsigned public offer.
                try await authority.validateForAuthentication(peer: found, identity: selected)
                try current(token, deadline)
                try requireOK(found.hostKey.withUnsafeBytes {
                    ftssh_approve_host_key(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, found.hostKey.count)
                })
                if let algorithms = selected.acceptedAlgorithms {
                    let encoded = Data(algorithms.joined(separator: ",").utf8)
                    try requireOK(encoded.withUnsafeBytes {
                        ftssh_set_publickey_algorithms(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, encoded.count)
                    })
                }
                let remainingMilliseconds = authenticationMilliseconds(until: deadline)
                try requireOK(selected.user.withCString { user in selected.publicKey.withUnsafeBytes { key in
                    if continuation != nil {
                        return ftssh_begin_publickey_interactive_authentication(native.pointer, user, selected.user.utf8.count,
                            key.bindMemory(to: UInt8.self).baseAddress, selected.publicKey.count, remainingMilliseconds)
                    }
                    return ftssh_begin_authentication(native.pointer, user, selected.user.utf8.count,
                        key.bindMemory(to: UInt8.self).baseAddress, selected.publicKey.count)
                } })
                var signed = false
                var continuedAccount: NativeSSHInteractiveAccount?
                while true {
                    try current(token, deadline)
                    let result = ftssh_authentication_step(native.pointer)
                    if result == FTSSH_OK { break }
                    if result == FTSSH_AUTH_PARTIAL_REQUIRED {
                        guard signed, let continuation else { throw NativeSSHError.invalidChallenge }
                        try await authority.validateForAuthentication(peer: found, identity: selected)
                        try await validateForwardingPath()
                        try current(token, deadline)
                        // Retain and cancel this provider only after actual
                        // first-factor evidence makes it part of this attempt.
                        interactiveAuthentication = continuation
                        continuedAccount = try await performInteractive(using: continuation, peer: found,
                            expectedUser: selected.user, firstFactor: .publicKey(authority, found, selected),
                            operation: token, deadline: deadline)
                        break
                    } else if result == FTSSH_SIGNATURE_NEEDED {
                        guard !signed else { throw NativeSSHError.invalidChallenge }
                        let bytes = try copyBytes(capacity: Int(FTSSH_CHALLENGE_CAPACITY), ftssh_copy_challenge)
                        let challenge = try NativeSSHChallenge(bytes: bytes, transportID: transportID, identity: selected)
                        try await validateForwardingPath()
                        try current(token, deadline)
                        let signature = try await authority.signature(for: challenge, peer: found)
                        try current(token, deadline)
                        try await validateForwardingPath()
                        try await authority.validateForAuthentication(peer: found, identity: selected)
                        try current(token, deadline)
                        guard (1...Int(FTSSH_SIGNATURE_CAPACITY)).contains(signature.count) else { throw NativeSSHError.invalidChallenge }
                        try requireOK(signature.withUnsafeBytes {
                            ftssh_supply_signature(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, signature.count)
                        })
                        signed = true
                    } else {
                        try requireAgain(result)
                        try await ready(directions: ftssh_directions(native.pointer), deadline: deadline)
                    }
                }
                guard signed else { throw NativeSSHError.invalidChallenge }
                let completed: ForwardingWitness
                if let continuation, let continuedAccount {
                    completed = .publicKeyAndInteractive(authority, selected, continuation, continuedAccount, found)
                } else { completed = .publicKey(authority, found, selected) }
                try await validateForwardingPath()
                try await completed.validateForAuthentication()
                try current(token, deadline)
                authorization = completed; phase = .authenticated
                return .init(peer: found, usedKeyboardInteractive: continuedAccount != nil)
            } onCancel: { [weak self] in
                authority.cancel(transportID: transportID)
                Task { await self?.close() }
            }
        } catch {
            await close()
            if Task.isCancelled { throw CancellationError() }
            if ContinuousClock.now >= deadline || error as? NativeSSHError == .timedOut
                || error as? NativeSSHError == .native(Int32(FTSSH_AUTH_TIMEOUT)) {
                throw NativeSSHError.authenticationTimedOut
            }
            throw error
        }
    }

    /// One explicit password attempt. The native method probe precedes the UI
    /// request; the secret is supplied once and retained only for this attempt.
    public func authenticate(usingPassword authority: any NativeSSHPasswordAuthentication,
                             timeout: Duration = .seconds(60)) async throws -> NativeSSHPeer {
        let deadline = try deadline(timeout)
        guard phase == .fresh, operation == nil else { throw phase == .closed ? NativeSSHError.closed : .busy }
        try Task.checkCancellation()
        let token = UUID(); operation = token; phase = .authenticating; passwordAuthentication = authority
        let transportID = self.transportID
        let timer = expiry(deadline, operation: token)
        defer { timer.cancel(); if operation == token { operation = nil } }
        do {
            return try await withTaskCancellationHandler {
                try await validateForwardingPath()
                while true {
                    try current(token, deadline)
                    let result = ftssh_handshake(native.pointer)
                    if result == FTSSH_OK { break }
                    try requireAgain(result)
                    try await ready(directions: ftssh_directions(native.pointer), deadline: deadline)
                }
                let found = try copyPeer()
                try await validateForwardingPath()
                try current(token, deadline)
                let account = try await authority.account(for: found)
                try await authority.validate(peer: found, account: account)
                try await validateForwardingPath()
                try current(token, deadline)
                try requireOK(found.hostKey.withUnsafeBytes {
                    ftssh_approve_host_key(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, found.hostKey.count)
                })
                try requireOK(account.user.withCString {
                    ftssh_begin_password_authentication(native.pointer, $0, account.user.utf8.count)
                })
                var supplied = false
                while true {
                    try current(token, deadline)
                    let result = ftssh_authentication_step(native.pointer)
                    if result == FTSSH_OK { break }
                    if result == FTSSH_PASSWORD_NEEDED {
                        guard !supplied else { throw NativeSSHError.invalidChallenge }
                        try await authority.validate(peer: found, account: account)
                        try await validateForwardingPath()
                        try current(token, deadline)
                        var secret = try await authority.password(for: account, peer: found)
                        defer { secret.resetBytes(in: 0..<secret.count) }
                        try current(token, deadline)
                        try await authority.validate(peer: found, account: account)
                        try await validateForwardingPath()
                        try current(token, deadline)
                        guard (1...Int(FTSSH_PASSWORD_CAPACITY)).contains(secret.count) else { throw NativeSSHError.invalidInput }
                        try requireOK(secret.withUnsafeBytes {
                            ftssh_supply_password(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, secret.count)
                        })
                        supplied = true
                    } else {
                        try requireAgain(result)
                        try await ready(directions: ftssh_directions(native.pointer), deadline: deadline)
                    }
                }
                guard supplied else { throw NativeSSHError.invalidChallenge }
                try await authority.validate(peer: found, account: account)
                try await validateForwardingPath()
                try current(token, deadline)
                authorization = .password(authority, found, account); phase = .authenticated
                return found
            } onCancel: { [weak self] in
                authority.cancel(transportID: transportID)
                Task { await self?.close() }
            }
        } catch {
            await close()
            if Task.isCancelled { throw CancellationError() }
            if ContinuousClock.now >= deadline || error as? NativeSSHError == .timedOut {
                throw NativeSSHError.authenticationTimedOut
            }
            throw error
        }
    }

    /// Keyboard-interactive preserves libssh2's synchronous callback contract
    /// on a bounded native worker. While that worker owns the session, this
    /// actor handles only its copied challenges and notification descriptor.
    public func authenticate(usingInteractive authority: any NativeSSHInteractiveAuthentication,
                             timeout: Duration = .seconds(60)) async throws -> NativeSSHPeer {
        let deadline = try deadline(timeout)
        guard phase == .fresh, operation == nil else { throw phase == .closed ? NativeSSHError.closed : .busy }
        try Task.checkCancellation()
        let token = UUID(); operation = token; phase = .authenticating; interactiveAuthentication = authority
        let transportID = self.transportID
        let timer = expiry(deadline, operation: token)
        defer { timer.cancel(); if operation == token { operation = nil } }
        do {
            return try await withTaskCancellationHandler {
                try await validateForwardingPath()
                while true {
                    try current(token, deadline)
                    let result = ftssh_handshake(native.pointer)
                    if result == FTSSH_OK { break }
                    try requireAgain(result)
                    try await ready(directions: ftssh_directions(native.pointer), deadline: deadline)
                }
                let found = try copyPeer()
                let account = try await performInteractive(using: authority, peer: found,
                    expectedUser: nil, firstFactor: nil, operation: token, deadline: deadline)
                authorization = .interactive(authority, found, account); phase = .authenticated
                return found
            } onCancel: { [weak self] in
                authority.cancel(transportID: transportID)
                Task { await self?.close() }
            }
        } catch {
            await close()
            if Task.isCancelled { throw CancellationError() }
            if ContinuousClock.now >= deadline || error as? NativeSSHError == .timedOut
                || error as? NativeSSHError == .native(Int32(FTSSH_AUTH_TIMEOUT)) {
                throw NativeSSHError.authenticationTimedOut
            }
            throw error
        }
    }

    /// Both standalone and additional-factor exchanges keep the same bounded
    /// worker ownership, prompt/response validation and off-executor join.
    /// A continuation never probes "none", reapproves a host or resets time.
    private func performInteractive(using authority: any NativeSSHInteractiveAuthentication, peer: NativeSSHPeer,
                                    expectedUser: String?, firstFactor: ForwardingWitness?, operation token: UUID,
                                    deadline: ContinuousClock.Instant) async throws -> NativeSSHInteractiveAccount {
        try await validateForwardingPath()
        try await firstFactor?.validateForAuthentication()
        try current(token, deadline)
        let account = try await authority.account(for: peer)
        try current(token, deadline)
        // SSH usernames are wire bytes. Canonical Unicode equivalence must not
        // let the second provider select a differently encoded remote account.
        if let expectedUser, !account.user.utf8.elementsEqual(expectedUser.utf8) {
            throw NativeSSHError.invalidChallenge
        }
        try await validateInteractive(authority, peer: peer, account: account, firstFactor: firstFactor,
            operation: token, deadline: deadline)
        if firstFactor == nil {
            try requireOK(peer.hostKey.withUnsafeBytes {
                ftssh_approve_host_key(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, peer.hostKey.count)
            })
        }
        try requireOK(native.beginInteractive(user: account.user,
            timeoutMilliseconds: authenticationMilliseconds(until: deadline), continuing: firstFactor != nil))
        var answered: UInt32 = 0
        while true {
            try current(token, deadline)
            let result = ftssh_authentication_step(native.pointer)
            if result == FTSSH_INTERACTIVE_FINISHED {
                let settled = await finishInteractive()
                try current(token, deadline)
                try requireOK(settled)
                break
            }
            if result == FTSSH_INTERACTIVE_NEEDED {
                var bytes = Data(count: Int(FTSSH_INTERACTIVE_CHALLENGE_CAPACITY))
                var length = 0, round: UInt32 = 0
                let copied = bytes.withUnsafeMutableBytes {
                    ftssh_copy_interactive_challenge(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress,
                        Int(FTSSH_INTERACTIVE_CHALLENGE_CAPACITY), &length, &round)
                }
                try requireOK(copied)
                guard (0...bytes.count).contains(length), round == answered + 1 else { throw NativeSSHError.invalidChallenge }
                bytes.count = length
                let challenge = try NativeSSHInteractiveChallenge(bytes: bytes, round: round,
                    transportID: transportID, account: account)
                try await validateInteractive(authority, peer: peer, account: account, firstFactor: firstFactor,
                    operation: token, deadline: deadline)
                var responses = try await authority.responses(for: challenge, peer: peer)
                defer { for index in responses.indices { responses[index].resetBytes(in: 0..<responses[index].count) } }
                try current(token, deadline)
                try await validateInteractive(authority, peer: peer, account: account, firstFactor: firstFactor,
                    operation: token, deadline: deadline)
                var encoded = try challenge.encodedResponses(responses)
                defer { encoded.resetBytes(in: 0..<encoded.count) }
                try requireOK(encoded.withUnsafeBytes {
                    ftssh_supply_interactive_responses(native.pointer, round,
                        $0.bindMemory(to: UInt8.self).baseAddress, encoded.count)
                })
                answered = round
            } else {
                try requireAgain(result)
                // The worker's notification pipe, never its live SSH socket.
                try await ready(directions: Int32(FTSSH_READ), deadline: deadline)
            }
        }
        guard answered > 0 else { throw NativeSSHError.invalidChallenge }
        try await validateInteractive(authority, peer: peer, account: account, firstFactor: firstFactor,
            operation: token, deadline: deadline)
        return account
    }

    private func validateInteractive(_ authority: any NativeSSHInteractiveAuthentication, peer: NativeSSHPeer,
                                     account: NativeSSHInteractiveAccount, firstFactor: ForwardingWitness?,
                                     operation token: UUID, deadline: ContinuousClock.Instant) async throws {
        try await validateForwardingPath()
        try current(token, deadline)
        try await authority.validate(peer: peer, account: account)
        try await firstFactor?.validateForAuthentication()
        try current(token, deadline)
    }

    private func authenticationMilliseconds(until deadline: ContinuousClock.Instant) -> UInt32 {
        let remaining = ContinuousClock.now.duration(to: deadline).components
        return UInt32(max(1, min(120_000, remaining.seconds * 1_000
            + (remaining.attoseconds + 999_999_999_999_999) / 1_000_000_000_000_000)))
    }

    /// Explicit remote side effect. Does not occur as part of authenticate/import.
    public func openShell(geometry: NativeSSHGeometry, timeout: Duration = .seconds(15)) async throws {
        try await openChannel(timeout: timeout) {
            ftssh_begin_shell(native.pointer, geometry.columns, geometry.rows, geometry.pixelWidth, geometry.pixelHeight)
        }
    }

    /// Runs one remote command instead of a shell: no PTY, so the channel
    /// carries its bytes unchanged (a mux socket relay such as
    /// `nc -N -U <socket>`), and its stderr is discarded. Printable ASCII only.
    public func openCommand(_ command: String, timeout: Duration = .seconds(15)) async throws {
        let bytes = Array(command.utf8)
        guard !bytes.isEmpty, bytes.count <= Int(FTSSH_COMMAND_CAPACITY),
              bytes.allSatisfy({ (32...126).contains($0) }) else { throw NativeSSHError.invalidInput }
        try await openChannel(timeout: timeout) {
            bytes.withUnsafeBufferPointer { buffer in
                buffer.withMemoryRebound(to: CChar.self) { ftssh_begin_command(native.pointer, $0.baseAddress, bytes.count) }
            }
        }
    }

    /// Start the SFTP subsystem on this separately authenticated owner. Shell,
    /// exec, terminal-driver and forwarding APIs cannot use this owner afterward.
    public func startSFTP(timeout: Duration = .seconds(15)) async throws {
        try await performSFTP(starting: true, timeout: timeout) { token, deadline in
            try requireSFTPOK(ftssh_begin_sftp(native.pointer))
            _ = try await driveSFTP(token, deadline: deadline, starting: true)
            phase = .sftp
        }
    }

    /// Resolve the path and return one bounded directory listing. Dot entries
    /// are omitted. A full listing is distinguished from a truncated one by
    /// reading at most one additional admissible entry; it never buffers a
    /// complete unbounded remote directory.
    public func listSFTPDirectory(path: String, limit: Int = 512,
                                  timeout: Duration = .seconds(15)) async throws -> NativeSFTPDirectoryListing {
        let pathBytes = try sftpPath(path)
        guard (1...512).contains(limit) else { throw NativeSFTPError.invalidLimit }
        guard sftpFileMode == nil else { throw NativeSSHError.busy }
        return try await performSFTP(timeout: timeout) { token, deadline in
            try beginSFTP(Int32(FTSSH_SFTP_REALPATH), bytes: pathBytes)
            _ = try await driveSFTP(token, deadline: deadline)
            let resolved = try sftpResult(capacity: Int(FTSSH_SFTP_PATH_CAPACITY)).bytes
            guard let canonical = String(data: resolved, encoding: .utf8),
                  NativeSFTPDirectoryListing.isCanonicalPath(canonical) else {
                throw NativeSFTPError.malformedResponse
            }
            try beginSFTP(Int32(FTSSH_SFTP_OPEN_DIRECTORY), bytes: resolved)
            _ = try await driveSFTP(token, deadline: deadline)
            var entries: [NativeSFTPDirectoryEntry] = []
            var names: Set<Data> = []
            var listingBytes = resolved.count, examined = 0
            var truncated = false
            while true {
                try current(token, deadline)
                try beginSFTP(Int32(FTSSH_SFTP_READ_DIRECTORY))
                if try await driveSFTP(token, deadline: deadline) { break }
                let result = try sftpResult(capacity: Int(FTSSH_SFTP_NAME_CAPACITY))
                examined += 1
                guard examined <= 4096, let name = String(data: result.bytes, encoding: .utf8),
                      !name.isEmpty, !result.bytes.contains(0), !result.bytes.contains(47) else {
                    throw NativeSFTPError.malformedResponse
                }
                if examined.isMultiple(of: 32) { await Task.yield(); try current(token, deadline) }
                if name == "." || name == ".." { continue }
                guard names.insert(result.bytes).inserted else { throw NativeSFTPError.malformedResponse }
                let cost = result.bytes.count + 64
                if entries.count == limit || cost > 1_048_576 - listingBytes {
                    truncated = true
                    break
                }
                listingBytes += cost
                entries.append(.init(name: name, attributes: result.attributes))
            }
            try beginSFTP(Int32(FTSSH_SFTP_CLOSE_HANDLE))
            _ = try await driveSFTP(token, deadline: deadline)
            return .init(path: canonical, entries: entries, isTruncated: truncated)
        }
    }

    /// Opens exactly one regular file. Exclusive creation never truncates,
    /// replaces, resumes, or seeks an existing remote destination.
    public func openSFTPFile(path: String, mode: NativeSFTPFileMode,
                             timeout: Duration = .seconds(15)) async throws -> NativeSFTPFileAttributes {
        let pathBytes = try sftpPath(path)
        guard sftpFileMode == nil else { throw NativeSSHError.busy }
        return try await performSFTP(timeout: timeout) { token, deadline in
            try beginSFTP(mode == .read ? Int32(FTSSH_SFTP_OPEN_READ) : Int32(FTSSH_SFTP_CREATE_EXCLUSIVE),
                          bytes: pathBytes)
            _ = try await driveSFTP(token, deadline: deadline)
            try beginSFTP(Int32(FTSSH_SFTP_FSTAT))
            _ = try await driveSFTP(token, deadline: deadline)
            let attributes = try sftpResult().attributes
            guard attributes.kind == .regularFile else { throw NativeSFTPError.unsupportedFile }
            sftpFileMode = mode
            return attributes
        }
    }

    /// Empty data is remote EOF. Every call has a fixed maximum and does not
    /// preload or retain the rest of the remote file.
    public func readSFTPFile(maximumBytes: Int = 65_536,
                             timeout: Duration = .seconds(15)) async throws -> Data {
        guard (1...Int(FTSSH_SFTP_IO_CAPACITY)).contains(maximumBytes) else { throw NativeSFTPError.invalidLimit }
        guard sftpFileMode == .read else { throw phase == .closed ? NativeSSHError.closed : .busy }
        return try await performSFTP(timeout: timeout) { token, deadline in
            try beginSFTP(Int32(FTSSH_SFTP_READ_FILE), length: maximumBytes)
            _ = try await driveSFTP(token, deadline: deadline)
            return try sftpResult(capacity: maximumBytes).bytes
        }
    }

    /// Returns the complete chunk length only after the SFTP server acknowledges
    /// all of it. Failure or cancellation may leave a partial remote file; no
    /// rollback, replay, or automatic resume is implied.
    public func writeSFTPFile(_ bytes: Data, timeout: Duration = .seconds(15)) async throws -> Int {
        guard (1...Int(FTSSH_SFTP_IO_CAPACITY)).contains(bytes.count) else { throw NativeSFTPError.invalidLimit }
        guard sftpFileMode == .createExclusive else { throw phase == .closed ? NativeSSHError.closed : .busy }
        return try await performSFTP(timeout: timeout) { token, deadline in
            try beginSFTP(Int32(FTSSH_SFTP_WRITE_FILE), bytes: bytes)
            _ = try await driveSFTP(token, deadline: deadline)
            let result = try sftpResult()
            guard result.count == bytes.count else { throw NativeSFTPError.malformedResponse }
            return result.count
        }
    }

    public func statSFTPFile(timeout: Duration = .seconds(15)) async throws -> NativeSFTPFileAttributes {
        guard sftpFileMode != nil else { throw phase == .closed ? NativeSSHError.closed : .busy }
        return try await performSFTP(timeout: timeout) { token, deadline in
            try beginSFTP(Int32(FTSSH_SFTP_FSTAT))
            _ = try await driveSFTP(token, deadline: deadline)
            let attributes = try sftpResult().attributes
            guard attributes.kind == .regularFile else { throw NativeSFTPError.unsupportedFile }
            return attributes
        }
    }

    public func closeSFTPFile(timeout: Duration = .seconds(15)) async throws {
        guard sftpFileMode != nil else { return }
        try await performSFTP(timeout: timeout) { token, deadline in
            try beginSFTP(Int32(FTSSH_SFTP_CLOSE_HANDLE))
            _ = try await driveSFTP(token, deadline: deadline)
            sftpFileMode = nil
        }
    }

    private func sftpPath(_ path: String) throws -> Data {
        let bytes = Data(path.utf8)
        guard !bytes.isEmpty, bytes.count <= Int(FTSSH_SFTP_PATH_CAPACITY), !bytes.contains(0) else {
            throw NativeSFTPError.invalidPath
        }
        return bytes
    }

    private func performSFTP<Value: Sendable>(starting: Bool = false, timeout: Duration,
        _ body: (UUID, ContinuousClock.Instant) async throws -> Value) async throws -> Value {
        let deadline = try deadline(timeout)
        guard phase == (starting ? .authenticated : .sftp), operation == nil, let authority = authorization else {
            throw phase == .closed ? NativeSSHError.closed : .busy
        }
        try Task.checkCancellation()
        let token = UUID(); operation = token
        if starting { phase = .opening }
        let timer = expiry(deadline, operation: token)
        defer { timer.cancel(); if operation == token { operation = nil } }
        let outcome: Result<Value, NativeSFTPError>
        do {
            outcome = try await withTaskCancellationHandler {
                try await authority.validate()
                try await validateForwardingPath()
                try current(token, deadline)
                let result: Result<Value, NativeSFTPError>
                do { result = .success(try await body(token, deadline)) }
                catch let error as NativeSFTPError where error.isDirectoryLookupRefusal {
                    result = .failure(error)
                }
                try await authority.validate()
                try await validateForwardingPath()
                try current(token, deadline)
                return result
            } onCancel: { [weak self] in Task { await self?.close() } }
        } catch {
            await close()
            if Task.isCancelled { throw CancellationError() }
            if ContinuousClock.now >= deadline { throw NativeSSHError.timedOut }
            throw error
        }
        return try outcome.get()
    }

    private func beginSFTP(_ operation: Int32, bytes: Data? = nil, length: Int = 0) throws {
        let result: Int32
        if let bytes {
            result = bytes.withUnsafeBytes {
                ftssh_sftp_begin(native.pointer, operation, $0.bindMemory(to: UInt8.self).baseAddress, bytes.count)
            }
        } else { result = ftssh_sftp_begin(native.pointer, operation, nil, length) }
        try requireSFTPOK(result)
    }

    /// True means the completed read reached EOF. No borrowed path, buffer or
    /// attribute pointer spans this await: the C owner retains retry arguments.
    private func driveSFTP(_ token: UUID, deadline: ContinuousClock.Instant,
                           starting: Bool = false) async throws -> Bool {
        while true {
            try current(token, deadline)
            let result = starting ? ftssh_sftp_start_step(native.pointer) : ftssh_sftp_step(native.pointer)
            if result == FTSSH_OK { return false }
            if !starting, result == FTSSH_EOF { return true }
            guard result == FTSSH_AGAIN else { throw sftpError(result) }
            try await ready(directions: ftssh_directions(native.pointer), deadline: deadline)
        }
    }

    private func sftpResult(capacity: Int = 0) throws
        -> (bytes: Data, count: Int, attributes: NativeSFTPFileAttributes) {
        var bytes = Data(count: capacity), count = 0, attributes = ftssh_sftp_attributes()
        let result = bytes.withUnsafeMutableBytes {
            ftssh_sftp_copy_result(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress,
                capacity, &count, &attributes)
        }
        try requireSFTPOK(result)
        if capacity > 0 {
            guard count <= capacity else { throw NativeSFTPError.malformedResponse }
            bytes.count = count
        }
        return (bytes, count, .init(attributes))
    }

    private func requireSFTPOK(_ code: Int32) throws {
        guard code == FTSSH_OK else { throw sftpError(code) }
    }

    private func sftpError(_ code: Int32) -> any Error {
        if code == FTSSH_SFTP_ERROR || code == FTSSH_SFTP_LOOKUP_REFUSED {
            var status: UInt32 = 0
            if ftssh_sftp_status(native.pointer, &status) == FTSSH_OK {
                return code == FTSSH_SFTP_LOOKUP_REFUSED
                    ? NativeSFTPError.directoryUnavailable(status: status) : NativeSFTPError.server(status: status)
            }
        }
        if code == FTSSH_SFTP_RESPONSE { return NativeSFTPError.malformedResponse }
        return NativeSSHError.native(code)
    }

    private func openChannel(timeout: Duration, begin: () -> Int32) async throws {
        let deadline = try deadline(timeout)
        guard phase == .authenticated, operation == nil, let authority = authorization else {
            throw phase == .closed ? NativeSSHError.closed : .busy
        }
        try Task.checkCancellation()
        let token = UUID(); operation = token; phase = .opening
        let timer = expiry(deadline, operation: token)
        defer { timer.cancel(); if operation == token { operation = nil } }
        do {
            try await withTaskCancellationHandler {
                try await authority.validate()
                try await validateForwardingPath()
                try current(token, deadline)
                try requireOK(begin())
                while true {
                    try current(token, deadline)
                    let result = ftssh_shell_step(native.pointer)
                    if result == FTSSH_OK { break }
                    try requireAgain(result)
                    try await ready(directions: ftssh_directions(native.pointer), deadline: deadline)
                }
                try await authority.validate()
                try await validateForwardingPath()
                try current(token, deadline)
                phase = .live
            } onCancel: { [weak self] in Task { await self?.close() } }
        } catch {
            await close()
            if Task.isCancelled { throw CancellationError() }
            if ContinuousClock.now >= deadline { throw NativeSSHError.timedOut }
            throw error
        }
    }

    /// Copies one whole bounded unit or none. This is local adapter acceptance,
    /// never remote execution. The session owner must drive service afterward.
    public func admit(_ bytes: Data, channelID: UUID? = nil) throws -> NativeSSHWriteAdmission {
        try admit(bytes, authorized: .legacy(channelID))
    }
    package func admit(_ bytes: Data, driver: NativeSSHDriver) throws -> NativeSSHWriteAdmission {
        try admit(bytes, authorized: .driver(driver))
    }
    private func admit(_ bytes: Data, authorized: ChannelAuthorization) throws -> NativeSSHWriteAdmission {
        try Task.checkCancellation()
        guard phase == .live, completion == nil else { throw NativeSSHError.closed }
        try requireDriver(authorized)
        guard !bytes.isEmpty, bytes.count <= Self.maximumWriteBytes else { throw NativeSSHError.invalidInput }
        channelDriven = true
        // This owner ends an output-EOF attachment after bounded metadata
        // settlement. Do not accept new bytes into an undriven native slot;
        // the coordinator retains them as unsent on their original source.
        if requestedResize != nil || outputEnded { return .wouldBlock }
        let result = bytes.withUnsafeBytes {
            ftssh_admit_write(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, bytes.count)
        }
        if result == FTSSH_AGAIN { return .wouldBlock }
        try requireOK(result)
        waiter?.wake()
        return .accepted(bytes.count)
    }

    /// One liveness probe between service turns: a keepalive request that asks
    /// the server to reply, which advances `receivedBytes`. The owner decides
    /// how many silent intervals mean the server is gone. Start new probes at
    /// least 2 s apart; a deferred call may retry the existing pending handoff.
    package func keepalive(driver: NativeSSHDriver) throws -> NativeSSHKeepalive {
        guard phase == .live, completion == nil else { throw NativeSSHError.closed }
        try requireDriver(.driver(driver))
        guard operation == nil else { throw NativeSSHError.busy }
        let result = ftssh_keepalive(native.pointer)
        if result == FTSSH_OK { return .sent }
        if result == FTSSH_AGAIN { return .deferred }
        if result == FTSSH_UNSUPPORTED { return .unavailable }
        throw NativeSSHError.native(result)
    }

    /// One pending immutable resize. Retry after its service completion, rather
    /// than overwriting a request that libssh2 has partially transmitted.
    public func requestResize(_ geometry: NativeSSHGeometry, channelID: UUID? = nil) throws {
        try requestResize(geometry, authorized: .legacy(channelID))
    }
    package func requestResize(_ geometry: NativeSSHGeometry, driver: NativeSSHDriver) throws {
        try requestResize(geometry, authorized: .driver(driver))
    }
    private func requestResize(_ geometry: NativeSSHGeometry, authorized: ChannelAuthorization) throws {
        try Task.checkCancellation()
        guard phase == .live, completion == nil else { throw NativeSSHError.closed }
        try requireDriver(authorized)
        guard requestedResize == nil, !outputEnded else { throw NativeSSHError.busy }
        channelDriven = true; requestedResize = geometry; waiter?.wake()
    }

    /// Coalesces an owner notification even before service starts. The next
    /// service turn still performs bounded I/O, then returns without waiting for
    /// peer traffic. It does not cancel the connection or discard pending writes.
    /// This legacy notification is a no-op for a capability-owned attachment,
    /// even when its public channel UUID is supplied. It never grants ownership.
    public func wakeService(channelID: UUID? = nil) {
        guard phase == .live else { return }
        do { try requireDriver(.legacy(channelID)) } catch { return }
        serviceWakePending = true; waiter?.wake()
    }
    package func wakeService(driver: NativeSSHDriver) throws {
        guard phase == .live else { throw NativeSSHError.closed }
        try requireDriver(.driver(driver))
        serviceWakePending = true; waiter?.wake()
    }

    /// Compatibility for existing explicit UUID-bound channel drivers. The UUID
    /// authorizes that legacy surface only; it cannot access a package-capability
    /// attachment. Either claim permanently excludes every competing driver.
    public func claimTerminalChannel(_ channelID: UUID) throws {
        try Task.checkCancellation()
        guard phase == .live, !outputEnded else { throw NativeSSHError.closed }
        guard driver == nil, legacyChannelID == nil, operation == nil, !channelDriven else {
            throw NativeSSHError.busy
        }
        legacyChannelID = channelID
    }

    /// A shell can transfer into the terminal driver exactly once and only
    /// before raw channel I/O has consumed output or admitted input. No prior
    /// effects or partially transmitted resize can silently cross this boundary.
    package func claimTerminalDriver(transportID: UUID, channelID: UUID) throws -> NativeSSHDriver {
        try Task.checkCancellation()
        guard transportID == self.transportID, channelID == self.channelID else { throw NativeSSHError.invalidInput }
        guard phase == .live else { throw phase == .closed ? NativeSSHError.closed : .busy }
        guard driver == nil, legacyChannelID == nil, operation == nil, !channelDriven else { throw NativeSSHError.busy }
        let issued = NativeSSHDriver()
        driver = issued
        return issued
    }
    private func requireDriver(_ authorized: ChannelAuthorization) throws {
        switch authorized {
        case .legacy(let channel):
            guard driver == nil else { throw NativeSSHError.busy }
            guard legacyChannelID == channel else { throw NativeSSHError.invalidInput }
        case .driver(let candidate):
            guard driver == candidate, legacyChannelID == nil else { throw NativeSSHError.busy }
        }
    }

    /// One bounded receive/pump call at a time; admit and close remain available
    /// during readiness waits. At EOF consume optional completion evidence for
    /// at most two seconds, using readiness and bounded native work. Final bytes
    /// are delivered first; absent/ambiguous exit status is never invented.
    /// A readiness timeout preserves the connection and exact pending
    /// writes; cancellation explicitly aborts this owner, not an unrelated pane.
    public func service(timeout: Duration = .seconds(120), channelID: UUID? = nil) async throws -> NativeSSHServiceEvent {
        try await service(timeout: timeout, authorized: .legacy(channelID))
    }
    package func service(timeout: Duration = .seconds(120), driver: NativeSSHDriver) async throws -> NativeSSHServiceEvent {
        try await service(timeout: timeout, authorized: .driver(driver))
    }
    private func service(timeout: Duration, authorized: ChannelAuthorization) async throws -> NativeSSHServiceEvent {
        let deadline = try deadline(timeout)
        guard phase == .live else { throw NativeSSHError.closed }
        try requireDriver(authorized)
        guard operation == nil else { throw NativeSSHError.busy }
        try Task.checkCancellation()
        let token = UUID(); operation = token; channelDriven = true
        defer { if operation == token { operation = nil } }
        do {
            return try await withTaskCancellationHandler {
                while true {
                    try current(token, deadline)
                    if let completion { return try completedEvent(completion) }
                    if outputEnded {
                        var evidence = ftssh_completion()
                        let result = ftssh_completion_step(native.pointer, &evidence)
                        guard result == FTSSH_OK || result == FTSSH_AGAIN || result == FTSSH_YIELD else {
                            throw NativeSSHError.native(result)
                        }
                        if evidence.kind == FTSSH_EXIT_STATUS {
                            observedRemoteExit = .exitStatus(evidence.exit_status)
                        } else if evidence.kind == FTSSH_EXIT_SIGNAL {
                            let name = withUnsafeBytes(of: evidence.signal) {
                                String(decoding: $0.prefix(while: { $0 != 0 }), as: UTF8.self)
                            }
                            observedRemoteExit = .signal(name)
                        }
                        guard let completionDeadline else { throw NativeSSHError.invalidInput }
                        if result == FTSSH_OK || ContinuousClock.now >= completionDeadline {
                            let final = NativeSSHCompletion(remoteExit: observedRemoteExit, channelClosed: result == FTSSH_OK)
                            completion = final
                            return try completedEvent(final)
                        }
                        if result == FTSSH_YIELD { await Task.yield(); continue }
                        do { try await ready(directions: ftssh_directions(native.pointer), deadline: min(deadline, completionDeadline)) }
                        catch NativeSSHError.timedOut {
                            if phase == .live, operation == token, !Task.isCancelled,
                               ContinuousClock.now >= completionDeadline {
                                let final = NativeSSHCompletion(remoteExit: observedRemoteExit, channelClosed: false)
                                completion = final
                                return try completedEvent(final)
                            }
                            throw NativeSSHError.timedOut
                        }
                        continue
                    }
                    let before = try accounting()
                    let flush = ftssh_flush_write(native.pointer)
                    guard flush == FTSSH_OK || flush == FTSSH_AGAIN else { throw NativeSSHError.native(flush) }
                    var directions = flush == FTSSH_AGAIN ? ftssh_directions(native.pointer) : 0
                    var resized: NativeSSHGeometry?
                    if let requested = requestedResize, try accounting().pendingWriteBytes == 0 {
                        let result = ftssh_resize(native.pointer, requested.columns, requested.rows, requested.pixelWidth, requested.pixelHeight)
                        if result == FTSSH_OK { requestedResize = nil; resized = requested }
                        else { try requireAgain(result); directions |= ftssh_directions(native.pointer) }
                    }
                    var output = Data(count: 16384), count = 0
                    let result = output.withUnsafeMutableBytes {
                        ftssh_read(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, 16384, &count)
                    }
                    guard result == FTSSH_OK || result == FTSSH_AGAIN || result == FTSSH_EOF else { throw NativeSSHError.native(result) }
                    output.count = count
                    if result == FTSSH_EOF { outputEnded = true; completionDeadline = .now + .seconds(2) }
                    if result == FTSSH_AGAIN { directions |= ftssh_directions(native.pointer) }
                    let after = try accounting()
                    if count > 0 || resized != nil || serviceWakePending
                        || before.pendingWriteBytes != after.pendingWriteBytes {
                        serviceWakePending = false
                        return .init(output: output, endOfOutput: false, completion: nil, waitExpired: false, resized: resized, accounting: after)
                    }
                    if outputEnded { continue }
                    try await ready(directions: directions, deadline: deadline)
                }
            } onCancel: { [weak self] in Task { await self?.close() } }
        } catch NativeSSHError.timedOut {
            guard phase == .live, operation == token, !Task.isCancelled else {
                await close(); throw NativeSSHError.closed
            }
            return .init(output: Data(), endOfOutput: false, completion: nil, waitExpired: true, resized: nil, accounting: try accounting())
        } catch { await close(); throw error }
    }

    private func completedEvent(_ completion: NativeSSHCompletion) throws -> NativeSSHServiceEvent {
        serviceWakePending = false
        return .init(output: Data(), endOfOutput: true, completion: completion, waitExpired: false,
                     resized: nil, accounting: try accounting())
    }

    public func accounting() throws -> NativeSSHAccounting {
        let stats = try native.accounting()
        return .init(allocatedBytes: stats.allocated_bytes, peakAllocatedBytes: stats.peak_allocated_bytes,
                     pendingWriteBytes: stats.pending_write_bytes, locallyAcceptedBytes: stats.accepted_bytes,
                     channelAcceptedBytes: stats.channel_accepted_bytes, terminalError: stats.terminal_error,
                     receivedBytes: stats.received_bytes)
    }

    /// Immediate authority retirement precedes every suspension point. Concurrent
    /// close calls await the same worker/readiness teardown; delayed credential
    /// results cannot use the closed handle. Final stats remain readable.
    public func close() async {
        if let shutdown { await shutdown.value; return }
        phase = .closed; operation = nil
        sftpFileMode = nil
        authentication?.cancel(transportID: transportID)
        passwordAuthentication?.cancel(transportID: transportID)
        interactiveAuthentication?.cancel(transportID: transportID)
        for witness in forwardingWitnesses { witness.cancel() }
        forwardingWitnesses.removeAll()
        authentication = nil; passwordAuthentication = nil; interactiveAuthentication = nil; authorization = nil
        requestedResize = nil; serviceWakePending = false
        native.cancelInteractive()
        let settlement = interactiveSettlementTask()
        if settlement == nil { native.close() }
        let old = waiter; waiter = nil
        let task = Task<Void, Never> { [native] in
            await old?.stop()
            if let settlement {
                let result = await settlement.value
                native.interactiveFinished(result)
                native.close()
            }
        }
        shutdown = task
        await task.value
    }

    /// Both successful authentication and close await the same join. No C API
    /// call can overlap finish; the native owner is retained by this task until
    /// the dedicated dispatch queue has settled the synchronous worker.
    private func interactiveSettlementTask() -> Task<Int32, Never>? {
        guard native.interactiveOwned else { return nil }
        if let interactiveSettlement { return interactiveSettlement }
        native.markInteractiveFinishing()
        let task = Task<Int32, Never> { [native] in await native.finishInteractiveOffExecutor() }
        interactiveSettlement = task
        return task
    }

    private func finishInteractive() async -> Int32 {
        guard let task = interactiveSettlementTask() else { return Int32(FTSSH_STATE) }
        let result = await task.value
        native.interactiveFinished(result)
        return result
    }

    private func deadline(_ timeout: Duration) throws -> ContinuousClock.Instant {
        guard timeout > .zero, timeout <= .seconds(120) else { throw NativeSSHError.invalidInput }
        return .now + timeout
    }
    private func expiry(_ deadline: ContinuousClock.Instant, operation token: UUID) -> Task<Void, Never> {
        Task { [weak self] in
            do {
                try await ContinuousClock().sleep(until: deadline)
                try Task.checkCancellation()
                await self?.expire(token, deadline: deadline)
            }
            catch { }
        }
    }
    private func expire(_ token: UUID, deadline: ContinuousClock.Instant) async {
        // A cancelled old timer may already be queued on the actor. It cannot
        // close a subsequent operation or an idle authenticated connection.
        guard operation == token, ContinuousClock.now >= deadline else { return }
        await close()
    }
    private func current(_ token: UUID, _ deadline: ContinuousClock.Instant) throws {
        try Task.checkCancellation()
        guard ContinuousClock.now < deadline else { throw NativeSSHError.timedOut }
        guard phase != .closed, operation == token else { throw NativeSSHError.closed }
    }
    private func ready(directions: Int32, deadline: ContinuousClock.Instant) async throws {
        if directions & Int32(FTSSH_RETRY) != 0 {
            try Task.checkCancellation()
            guard ContinuousClock.now < deadline else { throw NativeSSHError.timedOut }
            await Task.yield()
            return
        }
        let next = try SocketReadiness(descriptor: ftssh_descriptor(native.pointer), directions: directions, deadline: deadline)
        waiter = next
        defer { if waiter === next { waiter = nil } }
        try await next.wait()
    }
    private func copyBytes(capacity: Int, _ copy: (OpaquePointer?, UnsafeMutablePointer<UInt8>?, Int, UnsafeMutablePointer<Int>?) -> Int32) throws -> Data {
        var bytes = Data(count: capacity), count = 0
        let result = bytes.withUnsafeMutableBytes { copy(native.pointer, $0.bindMemory(to: UInt8.self).baseAddress, capacity, &count) }
        try requireOK(result); bytes.count = count; return bytes
    }
    private func copyPeer() throws -> NativeSSHPeer {
        let key = try copyBytes(capacity: 65536, ftssh_copy_host_key)
        func method(_ id: Int32) throws -> String {
            var bytes = [CChar](repeating: 0, count: 129)
            try requireOK(ftssh_copy_method(native.pointer, id, &bytes, bytes.count))
            return String(decoding: bytes.prefix(while: { $0 != 0 }).map(UInt8.init(bitPattern:)), as: UTF8.self)
        }
        return try .init(transportID: transportID, endpoint: endpoint, hostKey: key,
            keyExchange: method(0), hostSignature: method(1), outboundCipher: method(2), inboundCipher: method(3),
            outboundMAC: method(4), inboundMAC: method(5), outboundCompression: method(6), inboundCompression: method(7))
    }
    private func requireOK(_ code: Int32) throws { guard code == FTSSH_OK else { throw NativeSSHError.native(code) } }
    private func requireAgain(_ code: Int32) throws { guard code == FTSSH_AGAIN else { throw NativeSSHError.native(code) } }
}

/// Access is actor-confined until deinit. The C destroy API retains ownership on
/// an unexpected library teardown error instead of freeing still-owned memory.
/// Native handle admission stays charged in that exceptional quarantine case.
private final class NativeHandle: @unchecked Sendable {
    private static let interactiveQueue = DispatchQueue(label: "org.frankenterm.ssh.interactive-settlement", attributes: .concurrent)
    private(set) var pointer: OpaquePointer?
    private var finalAccounting: ftssh_stats?
    private(set) var interactiveOwned = false
    private var interactiveFinishing = false
    init(_ pointer: OpaquePointer) { self.pointer = pointer }
    func beginInteractive(user: String, timeoutMilliseconds: UInt32, continuing: Bool = false) -> Int32 {
        guard !interactiveOwned else { return Int32(FTSSH_STATE) }
        let result = continuing ? ftssh_continue_interactive_authentication(pointer) : user.withCString {
            ftssh_begin_interactive_authentication(pointer, $0, user.utf8.count, timeoutMilliseconds)
        }
        if result == FTSSH_OK { interactiveOwned = true }
        return result
    }
    func cancelInteractive() {
        if interactiveOwned, !interactiveFinishing { _ = ftssh_cancel_interactive_authentication(pointer) }
    }
    func markInteractiveFinishing() { interactiveFinishing = true }
    func interactiveFinished(_ result: Int32) {
        interactiveFinishing = false
        // STATE/INVALID did not join and release the native worker. Preserve
        // ownership for quarantine instead of allowing ordinary C calls/free.
        if result != FTSSH_STATE, result != FTSSH_INVALID { interactiveOwned = false }
    }
    func finishInteractiveOffExecutor() async -> Int32 {
        await withCheckedContinuation { continuation in
            Self.interactiveQueue.async { [self] in
                continuation.resume(returning: ftssh_finish_interactive_authentication(pointer))
            }
        }
    }
    func forwarded(maximumNativeBytes: Int) throws -> NativeHandle {
        var child: OpaquePointer?
        let result = ftssh_forward_adopt(&pointer, maximumNativeBytes, &child)
        guard result == FTSSH_OK, let child else { throw NativeSSHError.native(result) }
        // This wrapper owns no native resources after transfer. The child's
        // aggregate accounting includes the retained outer library allocations.
        finalAccounting = ftssh_stats()
        return NativeHandle(child)
    }
    func accounting() throws -> ftssh_stats {
        if let finalAccounting { return finalAccounting }
        guard !interactiveOwned else { throw NativeSSHError.busy }
        var stats = ftssh_stats()
        let result = ftssh_get_stats(pointer, &stats)
        guard result == FTSSH_OK else { throw NativeSSHError.native(result) }
        return stats
    }
    func close() {
        guard pointer != nil else { return }
        guard !interactiveOwned else { cancelInteractive(); return }
        let result = ftssh_close(pointer)
        var stats = ftssh_stats()
        let copied = ftssh_get_stats(pointer, &stats)
        if result == FTSSH_OK {
            let destroyed = ftssh_destroy(&pointer)
            if destroyed != FTSSH_OK { stats.terminal_error = destroyed }
        } else { stats.terminal_error = result }
        if copied != FTSSH_OK { stats.terminal_error = copied }
        finalAccounting = stats
        // Keeping a closed pane's metadata must not occupy a live native handle
        // or its global admission slot. Unexpected teardown errors retain the
        // pointer and explicit terminalError for quarantine instead of freeing it.
    }
    deinit {
        if interactiveOwned, let pointer {
            // Ordinary close settles first. This last-owner fallback likewise
            // never destroys a session still owned by the callback worker.
            let abandoned = AbandonedInteractiveHandle(pointer: pointer)
            Self.interactiveQueue.async { abandoned.dispose() }
        } else { _ = ftssh_destroy(&pointer) }
    }
}

/// Only used after the last Swift owner disappears. No other C access can race
/// this transfer; native teardown still quarantines an unexpected join failure.
private struct AbandonedInteractiveHandle: @unchecked Sendable {
    let pointer: OpaquePointer
    func dispose() {
        _ = ftssh_cancel_interactive_authentication(pointer)
        _ = ftssh_finish_interactive_authentication(pointer)
        _ = ftssh_close(pointer)
        var owned: OpaquePointer? = pointer
        _ = ftssh_destroy(&owned)
    }
}

/// One finite readiness registration owns a duplicated descriptor until *all*
/// dispatch cancellation handlers have run. Closing the session cannot cause an
/// event on a newly reused descriptor. State and callbacks are queue-confined.
final class SocketReadiness: @unchecked Sendable {
    private static let queue = DispatchQueue(label: "org.frankenterm.ssh.readiness")
    private let descriptor: Int32, directions: Int32, deadline: ContinuousClock.Instant
    private var sources: [any DispatchSourceProtocol] = []
    private var continuation: CheckedContinuation<Void, Error>?
    private var stopContinuation: CheckedContinuation<Void, Never>?
    private var outcome: Result<Void, Error>?
    private var cancelling = 0, installed = false, finished = false

    init(descriptor: Int32, directions: Int32, deadline: ContinuousClock.Instant) throws {
        guard descriptor >= 0 else { throw NativeSSHError.closed }
        let copy = fcntl(descriptor, F_DUPFD_CLOEXEC, 0)
        guard copy >= 0 else { throw NativeSSHError.native(Int32(FTSSH_IO)) }
        self.descriptor = copy; self.directions = directions == 0 ? Int32(FTSSH_READ) : directions
        self.deadline = deadline
    }
    func wake() { Self.queue.async { self.finish(.success(())) } }
    func wait() async throws {
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                Self.queue.async { self.install(continuation) }
            }
        } onCancel: { Self.queue.async { self.finish(.failure(CancellationError())) } }
    }
    func stop() async {
        await withCheckedContinuation { continuation in
            Self.queue.async {
                if self.finished { continuation.resume(); return }
                self.stopContinuation = continuation
                self.finish(.failure(NativeSSHError.closed))
            }
        }
    }
    private func install(_ continuation: CheckedContinuation<Void, Error>) {
        self.continuation = continuation; installed = true
        if outcome != nil { complete(); return }
        let remaining = ContinuousClock.now.duration(to: deadline)
        guard remaining > .zero else { finish(.failure(NativeSSHError.timedOut)); return }
        if directions & Int32(FTSSH_READ) != 0 {
            let read = DispatchSource.makeReadSource(fileDescriptor: descriptor, queue: Self.queue)
            read.setEventHandler { self.finish(.success(())) }; sources.append(read)
        }
        if directions & Int32(FTSSH_WRITE) != 0 {
            let write = DispatchSource.makeWriteSource(fileDescriptor: descriptor, queue: Self.queue)
            write.setEventHandler { self.finish(.success(())) }; sources.append(write)
        }
        let timer = DispatchSource.makeTimerSource(queue: Self.queue)
        let parts = remaining.components
        let nanos = parts.seconds * 1_000_000_000 + parts.attoseconds / 1_000_000_000
        timer.schedule(deadline: .now() + .nanoseconds(Int(max(1, nanos))))
        timer.setEventHandler { self.finish(.failure(NativeSSHError.timedOut)) }; sources.append(timer)
        for source in sources { source.setCancelHandler { self.cancelled() }; source.resume() }
    }
    private func finish(_ result: Result<Void, Error>) {
        guard outcome == nil else { return }
        outcome = result
        guard installed else { return }
        cancelling = sources.count
        if cancelling == 0 { complete() }
        else { for source in sources { source.cancel() } }
    }
    private func cancelled() {
        cancelling -= 1
        if cancelling == 0 { sources.removeAll(); complete() }
    }
    private func complete() {
        guard !finished, let outcome else { return }
        finished = true
        _ = systemClose(descriptor)
        continuation?.resume(with: outcome); continuation = nil
        stopContinuation?.resume(); stopContinuation = nil
    }
}

private func systemClose(_ descriptor: Int32) -> Int32 {
#if canImport(Darwin)
    Darwin.close(descriptor)
#else
    Glibc.close(descriptor)
#endif
}
