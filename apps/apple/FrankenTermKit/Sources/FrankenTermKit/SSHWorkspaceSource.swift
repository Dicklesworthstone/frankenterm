import Foundation
#if canImport(Darwin)
import Darwin
#elseif canImport(Glibc)
import Glibc
#endif

/// Public, exporter-owned identity registry. Keep one registry per selected source
/// namespace; persist it before publishing an export. Names and array offsets are
/// lookup keys only, never the identities sent to another device.
public struct SSHWorkspaceRegistry: Codable, Sendable {
    public let exporterID: String, workspaceID: String, groupID: String, themeID: String
    private var entities: [String: String]

    public init() {
        exporterID = UUID().uuidString
        workspaceID = UUID().uuidString
        groupID = UUID().uuidString
        themeID = UUID().uuidString
        entities = [:]
    }

    fileprivate func validate() throws {
        guard entities.count <= 4096 else { throw FTError.limit("ssh.registry") }
        let ids = [exporterID, workspaceID, groupID, themeID] + Array(entities.values)
        guard Set(ids).count == ids.count else { throw FTError.malformed("ssh.registry_identity") }
        for id in ids { _ = try WorkspaceDocument.identifier(id) }
        for key in entities.keys {
            guard !key.isEmpty, key.utf8.count <= FTLimit.text else { throw FTError.limit("ssh.registry_key") }
        }
    }

    fileprivate mutating func id(_ kind: String, _ source: String) throws -> String {
        let key = kind + ":" + source
        if let existing = entities[key] { return existing }
        guard entities.count < 4096, key.utf8.count <= FTLimit.text else { throw FTError.limit("ssh.registry") }
        let value = UUID().uuidString
        entities[key] = value
        return value
    }
}

public struct SSHWorkspaceExport: Sendable {
    public let workspace: WorkspaceDocument
    public let portability: [AirGapArchive.Portability]
    /// Local-only selection hints. These paths are never encoded into the manifest.
    public let identityReferences: [String: String]
}

/// A bounded, passive export of an explicitly selected SSH configuration file.
/// This is deliberately not `ssh -G`: Match, local commands, environment
/// expansion, DNS and agent queries are never evaluated. The file entry point
/// resolves a bounded set of declarative Include files without executing SSH.
/// Unsupported effective semantics keep the affected route visibly inactive.
public struct SSHWorkspaceSource: Sendable {
    public static let maximumSourceBytes = 2 * 1024 * 1024
    public static let maximumLines = 16384
    public static let maximumAliases = 512
    public static let maximumExpandedJumpHosts = 3
    public static let maximumKnownHostHashComparisons = 131_072
    public static let maximumIncludedFiles = 64
    public static let maximumIncludeDepth = 8
    public static let maximumIncludeDirectoryEntries = 16_384
    public static let maximumKnownHostsFiles = 64
    public static let maximumKnownHostsFilesPerSetting = 16

    /// Public-only source inventory. A present but unsupported identity is an
    /// unresolved policy input, distinct from a reference whose files are absent.
    /// No private container bytes or passphrases can enter a validated snapshot.
    public struct PublicIdentitySnapshot: Sendable {
        public enum File: Equatable, Sendable {
            case present(Data), missing, unavailable
        }
        public let files: [String: File]

        public init(files: [String: File]) throws {
            guard files.count <= 256 else { throw FTError.limit("ssh.identity_references") }
            var normalized: [String: File] = [:], bytes = 0
            for (reference, file) in files {
                try Task.checkCancellation()
                guard reference.utf8.count <= FTLimit.text, SSHWorkspaceSource.localReference(reference),
                      !reference.split(separator: "/").contains("..") else { throw FTError.malformed("ssh.identity.reference") }
                switch file {
                case .present(let data):
                    guard data.count <= SSHWorkspaceSource.maximumSourceBytes - bytes else { throw FTError.limit("ssh.identity.bytes") }
                    bytes += data.count
                    normalized[reference] = .present(try SSHWorkspaceSource.publicKey(data).blob)
                case .missing, .unavailable: normalized[reference] = file
                }
            }
            self.files = normalized
        }
    }

    /// Explicit CertificateFile inputs, frozen independently of private keys.
    /// Admission verifies the complete user certificate and its CA signature;
    /// current validity and route restrictions are checked before authentication.
    public struct PublicCertificateSnapshot: Sendable {
        public enum File: Equatable, Sendable {
            case present(Data), missing, unavailable
        }
        public let files: [String: File]

        public init(files: [String: File]) throws {
            guard files.count <= 256 else { throw FTError.limit("ssh.certificate_references") }
            var normalized: [String: File] = [:], bytes = 0
            for (reference, file) in files {
                try Task.checkCancellation()
                guard reference.utf8.count <= FTLimit.text, SSHWorkspaceSource.localReference(reference),
                      !reference.split(separator: "/").contains("..") else { throw FTError.malformed("ssh.certificate.reference") }
                switch file {
                case .present(let data):
                    guard data.count <= SSHWorkspaceSource.maximumSourceBytes - bytes else { throw FTError.limit("ssh.certificate.bytes") }
                    bytes += data.count
                    normalized[reference] = .present(try SSHWorkspaceSource.userCertificate(data).blob)
                case .missing, .unavailable: normalized[reference] = file
                }
            }
            self.files = normalized
        }
    }

    /// A frozen public trust inventory. An absent file differs from a file that
    /// could not be read: only the former proves there were no records to apply.
    /// References stay on the exporter; the workspace carries keys and policy.
    public struct KnownHostsSnapshot: Sendable {
        public enum File: Equatable, Sendable {
            case present(Data), missing, unavailable
        }
        public let files: [String: File]

        public init(files: [String: File]) throws {
            guard files.count <= SSHWorkspaceSource.maximumKnownHostsFiles else { throw FTError.limit("ssh.known_hosts.files") }
            var bytes = 0, lines = 0
            for (reference, file) in files {
                try Task.checkCancellation()
                guard SSHWorkspaceSource.knownHostsReference(reference) else { throw FTError.malformed("ssh.known_hosts.reference") }
                if case .present(let data) = file {
                    guard data.count <= SSHWorkspaceSource.maximumSourceBytes - bytes else { throw FTError.limit("ssh.known_hosts.bytes") }
                    bytes += data.count
                    let count = data.reduce(into: 1) { if $1 == 10 { $0 += 1 } }
                    guard count <= SSHWorkspaceSource.maximumLines - lines else { throw FTError.limit("ssh.known_hosts.lines") }
                    lines += count
                }
            }
            self.files = files
        }
    }

    /// Exact public RevokedHostKeys inputs, including binary OpenSSH KRLs.
    /// Missing and unavailable sources remain distinct witnessed failures;
    /// neither means an empty revocation list. Paths stay local to the exporter.
    public struct HostRevocationSnapshot: Sendable {
        public enum File: Equatable, Sendable {
            case present(Data), missing, unavailable
        }
        public let files: [String: File]

        public init(files: [String: File]) throws {
            guard files.count <= SSHWorkspaceSource.maximumKnownHostsFiles else {
                throw FTError.limit("ssh.revocation.files")
            }
            var bytes = 0
            for (reference, file) in files {
                try Task.checkCancellation()
                guard SSHWorkspaceSource.knownHostsReference(reference) else {
                    throw FTError.malformed("ssh.revocation.reference")
                }
                if case .present(let data) = file {
                    guard data.count <= 256 * 1024,
                          data.count <= SSHWorkspaceSource.maximumSourceBytes - bytes else {
                        throw FTError.limit("ssh.revocation.bytes")
                    }
                    bytes += data.count
                }
            }
            self.files = files
        }
    }

    public let aliases: [String]
    private let configuration: Data
    private let directives: [Directive]
    private let globalProblems: [Problem]

    private struct Directive: Sendable {
        let section: Int
        let conditions: [[String]], keyword: String, arguments: [String]
    }
    private struct Problem: Sendable {
        let setting: String, reason: String
        let required: Bool
        init(_ setting: String, _ reason: String, required: Bool = true) {
            self.setting = setting; self.reason = reason; self.required = required
        }
    }
    private struct Resolution {
        let options: [String: [String]]
        let identities: [String], certificates: [String]
        var problems: [Problem]
    }
    private enum RouteContext: String {
        case destination = "route", firstHop = "transit_route", followingHop = "transit_via_route"
    }
    /// The config lookup name is distinct from its eventual HostName. Explicit
    /// jump user/port values have command-line precedence for this target only.
    private struct RouteTarget: Hashable {
        let alias: String
        var user: String? = nil
        var port: UInt16? = nil

        var isQualified: Bool { user != nil || port != nil }
        var registrySource: String {
            guard isQualified else { return alias }
            let account = user ?? ""
            return "\(alias.utf8.count):\(alias)\(account.utf8.count):\(account):\(port.map(String.init) ?? "")"
        }
        var trustRegistrySource: String {
            guard let port else { return alias }
            return "\(alias.utf8.count):\(alias):\(port)"
        }
        // Qualification must not disguise a repeated host or an alternative
        // textual spelling of an IP address as another safe chain member.
        var cycleIdentity: String { (try? WorkspaceDocument.host(alias)) ?? alias }
    }
    private struct RouteKey: Hashable {
        let target: RouteTarget, context: RouteContext
        var registryKind: String { context.rawValue + (target.isQualified ? "_qualified" : "") }
    }
    private struct PlannedRoute {
        let key: RouteKey, resolution: Resolution, jumps: [RouteKey]
    }
    private enum JumpFailure: Error {
        case unsupported, cycle, depth
        var problem: Problem {
            let reason: String
            switch self {
            case .unsupported:
                reason = "ProxyJump requires static [user@]host[:port] targets with numeric ports and brackets around IPv6 addresses. URIs, expansions, and ambiguous forms remain unresolved; no partial hop chain was exported."
            case .cycle:
                reason = "The expanded ProxyJump chain repeats a host alias or returns to its destination. The route remains inactive; no partial hop chain was exported."
            case .depth:
                reason = "The expanded ProxyJump chain exceeds the three-hop limit. The route remains inactive; no partial hop chain was exported."
            }
            return Problem("proxyjump", reason)
        }
    }
    private struct PublicKey {
        let algorithm: String, blob: Data
        func fingerprint<C: AirGapCryptography>(using crypto: C) -> String {
            "SHA256:" + crypto.sha256(blob).base64EncodedString().replacingOccurrences(of: "=", with: "")
        }
    }
    private struct CredentialCandidate {
        let key: PublicKey, certificate: SSHUserCertificate?, reference: String?
    }
    private struct KnownHost {
        enum Names {
            case patterns([String])
            case hashed(salt: Data, digest: Data)
        }
        let names: Names, marker: String, key: PublicKey?
    }
    private struct MatchBudget {
        var remaining = 8_000_000
        var hashComparisons = SSHWorkspaceSource.maximumKnownHostHashComparisons
        mutating func consume() throws {
            guard remaining > 0 else { throw FTError.limit("ssh.pattern_work") }
            remaining -= 1
        }
        mutating func consumeHash() throws {
            guard hashComparisons > 0 else { throw FTError.limit("ssh.known_hosts_hash_work") }
            hashComparisons -= 1
        }
    }

    public init(configuration: Data) throws {
        var parser = ConfigurationParser(homeDirectory: nil)
        try parser.parse(configuration, conditions: [], depth: 0)
        self.init(parser: parser)
    }

    /// Return the normal config only when the importer can read it as a file.
    public static func defaultConfiguration(in sshDirectory: URL) -> URL? {
        let config = sshDirectory.appendingPathComponent("config")
        guard config.isFileURL, FileManager.default.isReadableFile(atPath: config.path),
              (try? config.resolvingSymlinksInPath().resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true
        else { return nil }
        return config
    }

    /// The selected file is a USER configuration, including when it lives outside
    /// ~/.ssh. OpenSSH resolves every relative Include against ~/.ssh, not against
    /// the containing file. Only already-local files are admitted. Paths with
    /// tokens, environment variables, named-user tildes or unsupported glob syntax
    /// remain visible required omissions; no executable resolution is attempted.
    public static func loadUserConfiguration(_ url: URL,
        // NSHomeDirectory exists on every platform (homeDirectoryForCurrentUser is
        // unavailable in iOS, where this shared package also compiles).
        homeDirectory: URL = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)) throws -> SSHWorkspaceSource {
        guard url.isFileURL, homeDirectory.isFileURL else { throw FTError.malformed("ssh.include_path") }
        #if os(macOS) || os(iOS)
        let access = url.startAccessingSecurityScopedResource()
        defer { if access { url.stopAccessingSecurityScopedResource() } }
        #endif
        let home = ConfigurationParser.physicalURL(homeDirectory, isDirectory: true) ?? homeDirectory.standardizedFileURL
        var parser = ConfigurationParser(homeDirectory: home)
        // A missing selected file keeps its literal path and fails as a required omission.
        let root = ConfigurationParser.physicalURL(url, isDirectory: false) ?? url.standardizedFileURL
        try parser.load(root, conditions: [], depth: 0, required: true)
        return SSHWorkspaceSource(parser: parser)
    }

    private init(parser: ConfigurationParser) {
        configuration = parser.snapshot; aliases = parser.aliases
        directives = parser.directives; globalProblems = parser.problems
    }

    private struct ConfigurationParser {
        let homeDirectory: URL?
        var aliases: [String] = [], seen = Set<String>()
        var directives: [Directive] = [], problems: [Problem] = []
        var snapshot = Data("FrankenTerm/SSH-configuration-snapshot/v1\0".utf8)
        var sourceBytes = 0, sourceLines = 0, fileCount = 0, section = 0
        var directoryEntries = 0, includePatterns = 0, globBudget = MatchBudget()
        var activeFiles = Set<FileIdentity>()

        struct FileIdentity: Hashable { let device: UInt64, inode: UInt64 }

        mutating func unresolvedInclude(_ reason: String) {
            if !problems.contains(where: { $0.setting == "include" }) {
                problems.append(Problem("include", reason))
            }
        }

        mutating func parse(_ data: Data, conditions: [[String]], depth: Int) throws {
            try Task.checkCancellation()
            guard sourceBytes <= maximumSourceBytes - data.count else { throw FTError.limit("ssh.include_bytes") }
            sourceBytes += data.count
            let lines = try SSHWorkspaceSource.lines(data, site: "ssh.config")
            guard sourceLines <= maximumLines - lines.count else { throw FTError.limit("ssh.include_lines") }
            sourceLines += lines.count
            snapshot.appendBE(UInt64(data.count), bytes: 4); snapshot += data
            var patterns = ["*"], inMatch = false
            section += 1
            var currentSection = section
            for line in lines {
                try Task.checkCancellation()
                guard let (keyword, arguments) = try SSHWorkspaceSource.directive(line) else { continue }
                switch keyword {
                case "host":
                    guard arguments.count <= 128, arguments.allSatisfy({ $0.utf8.count <= 254 }) else { throw FTError.limit("ssh.host_patterns") }
                    patterns = arguments; inMatch = false; section += 1; currentSection = section
                    for alias in arguments where !alias.hasPrefix("!") && !alias.contains("*") && !alias.contains("?") {
                        guard !alias.isEmpty, alias.utf8.count <= 253,
                              !alias.unicodeScalars.contains(where: { $0.value <= 32 || $0.value == 127 }),
                              !alias.contains("/"), !alias.contains("\\"), !alias.contains("@"),
                              !alias.contains(","), !alias.contains("%"), !alias.contains("$") else {
                            throw FTError.malformed("ssh.host_alias")
                        }
                        var eligible = true
                        for condition in conditions {
                            if try !SSHWorkspaceSource.matches(alias, patterns: condition, budget: &globBudget) { eligible = false; break }
                        }
                        if eligible, seen.insert(alias).inserted { aliases.append(alias) }
                        guard aliases.count <= maximumAliases else { throw FTError.limit("ssh.aliases") }
                    }
                case "match":
                    inMatch = true
                    if !problems.contains(where: { $0.setting == "match" }) {
                        problems.append(Problem("match", "Match conditions and final/canonical passes were not evaluated. Resolve this route from a trusted live snapshot before using it."))
                    }
                case "include":
                    guard homeDirectory != nil, !inMatch else {
                        unresolvedInclude("Included configuration was not resolved in this source context. Its endpoints, identities, and required security policies remain unresolved.")
                        continue
                    }
                    for argument in arguments {
                        guard includePatterns < 256 else { throw FTError.limit("ssh.include_patterns") }
                        includePatterns += 1
                        guard let pattern = includePath(argument) else {
                            unresolvedInclude("An Include path requires unsupported token, environment, named-user, parent-directory, bracket or escape expansion. No command was run and affected routes remain inactive.")
                            continue
                        }
                        for included in try files(matching: pattern) {
                            // OpenSSH restores the containing Host/Match state
                            // after EACH included file. A Host * inside a file
                            // cannot escape the condition on its Include line.
                            try load(included, conditions: conditions + [patterns], depth: depth + 1)
                        }
                    }
                default:
                    if !inMatch {
                        directives.append(Directive(section: currentSection, conditions: conditions + [patterns],
                                                    keyword: keyword, arguments: arguments))
                    }
                }
            }
        }

        func includePath(_ argument: String) -> URL? {
            guard let homeDirectory, !argument.isEmpty, argument.utf8.count <= FTLimit.text,
                  !argument.contains("%"), !argument.contains("$"), !argument.contains("\\"),
                  !argument.contains("["), !argument.contains("]"),
                  !argument.unicodeScalars.contains(where: { $0.value < 32 || $0.value == 127 }),
                  !argument.split(separator: "/").contains("..") else { return nil }
            if argument.hasPrefix("~/") { return homeDirectory.appendingPathComponent(String(argument.dropFirst(2))) }
            if argument.hasPrefix("~") { return nil }
            if argument.hasPrefix("/") { return URL(fileURLWithPath: argument) }
            return homeDirectory.appendingPathComponent(".ssh").appendingPathComponent(argument)
        }

        mutating func files(matching pattern: URL) throws -> [URL] {
            let components = pattern.pathComponents.filter { $0 != "/" && $0 != "." }
            guard !components.isEmpty, components.count <= 32 else { throw FTError.limit("ssh.include_path_depth") }
            var candidates = [URL(fileURLWithPath: "/", isDirectory: true)]
            for component in components {
                try Task.checkCancellation()
                var next: [URL] = []
                for directory in candidates {
                    if component.contains("*") || component.contains("?") {
                        for name in try directoryNames(directory) {
                            if name.hasPrefix("."), !component.hasPrefix(".") { continue }
                            if try SSHWorkspaceSource.glob(name, component, budget: &globBudget) {
                                next.append(directory.appendingPathComponent(name))
                            }
                        }
                    } else { next.append(directory.appendingPathComponent(component)) }
                    guard next.count <= maximumIncludedFiles else { throw FTError.limit("ssh.include_matches") }
                }
                candidates = next
            }
            // POSIX glob's C lexical order, stable regardless of directory order.
            return candidates.sorted { $0.path.utf8.lexicographicallyPrecedes($1.path.utf8) }
        }

        mutating func directoryNames(_ url: URL) throws -> [String] {
            guard let descriptor = try Self.openLocal(url, directory: true) else { return [] }
            guard let directory = fdopendir(descriptor) else { close(descriptor); throw FTError.unsupported("ssh.include_directory") }
            defer { closedir(directory) }
            var result: [String] = []
            while true {
                try Task.checkCancellation()
                errno = 0
                guard let entry = readdir(directory) else {
                    guard errno == 0 else { throw FTError.unsupported("ssh.include_directory") }
                    break
                }
                guard directoryEntries < maximumIncludeDirectoryEntries else { throw FTError.limit("ssh.include_directory_entries") }
                directoryEntries += 1
                let nameCapacity = MemoryLayout.size(ofValue: entry.pointee.d_name)
                let name = withUnsafePointer(to: &entry.pointee.d_name) {
                    $0.withMemoryRebound(to: CChar.self, capacity: nameCapacity) { String(validatingCString: $0) }
                }
                guard let name else { throw FTError.malformed("ssh.include_filename") }
                if name != ".", name != ".." { result.append(name) }
            }
            return result
        }

        static func requireLocal(_ url: URL) throws {
            #if os(macOS) || os(iOS)
            let values = try url.resourceValues(forKeys: [.volumeIsLocalKey, .isUbiquitousItemKey, .ubiquitousItemDownloadingStatusKey])
            guard values.volumeIsLocal == true,
                  values.isUbiquitousItem != true || values.ubiquitousItemDownloadingStatus == .current else {
                throw FTError.unsupported("ssh.include_not_local")
            }
            #endif
        }

        /// The physical path of an existing selected file or home directory.
        /// Foundation's `resolvingSymlinksInPath` strips a leading `/private` on
        /// Darwin, yielding `/var/...` or `/tmp/...` whose first component is
        /// itself a symbolic link, so the O_NOFOLLOW walk below would reject
        /// every include. `realpath(3)` returns the real location instead.
        static func physicalURL(_ url: URL, isDirectory: Bool) -> URL? {
            guard let resolved = realpath(url.path, nil) else { return nil }
            defer { free(resolved) }
            return URL(fileURLWithPath: String(cString: resolved), isDirectory: isDirectory)
        }

        /// Walk from a held directory descriptor; O_NOFOLLOW applies to EVERY
        /// path component, so an included symlink cannot evade cycle/locality
        /// checks by pointing at a different directory or a special file.
        static func openLocal(_ url: URL, directory: Bool) throws -> Int32? {
            let components = url.pathComponents.filter { $0 != "/" && $0 != "." }
            guard !components.contains(".."), components.count <= 32 else { throw FTError.malformed("ssh.include_path") }
            var current = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC)
            guard current >= 0 else { throw FTError.unsupported("ssh.include_directory") }
            defer { if current >= 0 { close(current) } }
            var path = URL(fileURLWithPath: "/", isDirectory: true)
            for (index, component) in components.enumerated() {
                try Task.checkCancellation()
                path.appendPathComponent(component)
                do { try requireLocal(path) }
                catch let error as CocoaError where error.code == .fileReadNoSuchFile || error.code == .fileNoSuchFile {
                    // Resource metadata may follow a dangling symbolic link.
                    // Only an absent directory entry is an absent source; a
                    // present link must never authorize a different fallback.
                    var metadata = stat()
                    let status = component.withCString { fstatat(current, $0, &metadata, AT_SYMLINK_NOFOLLOW) }
                    if status < 0, errno == ENOENT { return nil }
                    throw FTError.unsupported("ssh.include_file")
                }
                let needsDirectory = directory || index < components.count - 1
                let flags = O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK | (needsDirectory ? O_DIRECTORY : 0)
                let next = component.withCString { openat(current, $0, flags) }
                if next < 0 {
                    let code = errno
                    if code == ENOENT { return nil }
                    if code == ENOTDIR {
                        var metadata = stat()
                        let status = component.withCString { fstatat(current, $0, &metadata, AT_SYMLINK_NOFOLLOW) }
                        if status == 0, metadata.st_mode & S_IFMT != S_IFLNK { return nil }
                    }
                    throw FTError.unsupported("ssh.include_file")
                }
                close(current); current = next
            }
            let result = current; current = -1
            return result
        }

        mutating func load(_ url: URL, conditions: [[String]], depth: Int, required: Bool = false) throws {
            try Task.checkCancellation()
            guard depth <= maximumIncludeDepth, fileCount < maximumIncludedFiles else { throw FTError.limit("ssh.include_files_or_depth") }
            // A file URL does not authorize network-backed or cloud-placeholder
            // reads. Reject symbolic links rather than silently changing sources.
            guard let descriptor = try Self.openLocal(url, directory: false) else {
                if required { throw FTError.unsupported("ssh.include_file") }
                return
            }
            let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
            defer { try? handle.close() }
            var before = stat()
            guard fstat(descriptor, &before) == 0, before.st_mode & S_IFMT == S_IFREG,
                  before.st_size >= 0, before.st_size <= maximumSourceBytes - sourceBytes else { throw FTError.limit("ssh.include_file") }
            guard (before.st_uid == getuid() || before.st_uid == 0), before.st_mode & 0o022 == 0 else { throw FTError.unsupported("ssh.include_permissions") }
            let identity = FileIdentity(device: UInt64(truncatingIfNeeded: before.st_dev), inode: UInt64(truncatingIfNeeded: before.st_ino))
            guard activeFiles.insert(identity).inserted else { throw FTError.malformed("ssh.include_cycle") }
            defer { activeFiles.remove(identity) }
            fileCount += 1
            var data = Data()
            let remaining = maximumSourceBytes - sourceBytes
            while let chunk = try handle.read(upToCount: min(65_536, remaining + 1 - data.count)), !chunk.isEmpty {
                try Task.checkCancellation()
                guard chunk.count <= remaining - data.count else { throw FTError.limit("ssh.include_bytes") }
                data += chunk
            }
            var after = stat()
            guard fstat(descriptor, &after) == 0, after.st_size == before.st_size, data.count == before.st_size else { throw FTError.stale }
            #if canImport(Darwin)
            guard before.st_mtimespec.tv_sec == after.st_mtimespec.tv_sec, before.st_mtimespec.tv_nsec == after.st_mtimespec.tv_nsec,
                  before.st_ctimespec.tv_sec == after.st_ctimespec.tv_sec, before.st_ctimespec.tv_nsec == after.st_ctimespec.tv_nsec else { throw FTError.stale }
            #else
            guard before.st_mtim.tv_sec == after.st_mtim.tv_sec, before.st_mtim.tv_nsec == after.st_mtim.tv_nsec,
                  before.st_ctim.tv_sec == after.st_ctim.tv_sec, before.st_ctim.tv_nsec == after.st_ctim.tv_nsec else { throw FTError.stale }
            #endif
            let name = Data(url.path.utf8)
            guard name.count <= FTLimit.text else { throw FTError.limit("ssh.include_path") }
            snapshot.appendBE(UInt64(name.count), bytes: 4); snapshot += name
            try parse(data, conditions: conditions, depth: depth)
        }
    }

    /// Returns references from the selected concrete aliases and their complete
    /// supported jump chains. `loadPublicIdentityFiles` reads only these selected
    /// references; do not enumerate the user's .ssh directory or treat these
    /// strings as shell instructions.
    public func identityFileReferences(for selectedAliases: [String]) throws -> [String] {
        try validateSelection(selectedAliases)
        var seen = Set<String>(), result: [String] = [], budget = MatchBudget()
        for route in try plan(selectedAliases, budget: &budget) {
            for reference in route.resolution.identities where Self.localReference(reference) {
                if seen.insert(reference).inserted { result.append(reference) }
            }
        }
        guard result.count <= 256 else { throw FTError.limit("ssh.identity_references") }
        return result
    }

    /// Only explicit CertificateFile declarations for the selected route graph.
    /// No implicit -cert.pub paths, agent identities, or private files are read.
    public func certificateFileReferences(for selectedAliases: [String]) throws -> [String] {
        try validateSelection(selectedAliases)
        var seen = Set<String>(), result: [String] = [], budget = MatchBudget()
        for route in try plan(selectedAliases, budget: &budget) {
            for reference in route.resolution.certificates where Self.localReference(reference) {
                if seen.insert(reference).inserted { result.append(reference) }
            }
        }
        guard result.count <= 256 else { throw FTError.limit("ssh.certificate_references") }
        return result
    }

    /// Freeze exact public certificate files without probing a private sibling.
    /// Missing, malformed, unsafe, or unreadable configured certificates remain
    /// visible blockers for their own routes; unrelated routes can still export.
    public func loadPublicCertificateFiles(for selectedAliases: [String],
        homeDirectory: URL = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)) throws -> PublicCertificateSnapshot {
        guard homeDirectory.isFileURL else { throw FTError.malformed("ssh.certificate.reference") }
        let home = ConfigurationParser.physicalURL(homeDirectory, isDirectory: true) ?? homeDirectory.standardizedFileURL
        var files: [String: PublicCertificateSnapshot.File] = [:], bytes = 0
        for reference in try certificateFileReferences(for: selectedAliases) {
            try Task.checkCancellation()
            guard !reference.split(separator: "/").contains("..") else { throw FTError.unsupported("ssh.certificate.reference") }
            let url = reference.hasPrefix("~/") ? home.appendingPathComponent(String(reference.dropFirst(2)))
                : URL(fileURLWithPath: reference)
            #if os(macOS) || os(iOS)
            let access = url.startAccessingSecurityScopedResource()
            defer { if access { url.stopAccessingSecurityScopedResource() } }
            #endif
            do {
                if let data = try Self.readLocalSourceFile(url,
                    remaining: min(FTLimit.key, Self.maximumSourceBytes - bytes), site: "ssh.certificate") {
                    bytes += data.count
                    if let certificate = try? Self.userCertificate(data) { files[reference] = .present(certificate.blob) }
                    else { files[reference] = .unavailable }
                } else { files[reference] = .missing }
            } catch is CancellationError { throw CancellationError() }
            catch let error as FTError {
                if case .limit = error { throw error }
                files[reference] = .unavailable
            } catch { files[reference] = .unavailable }
        }
        return try PublicCertificateSnapshot(files: files)
    }

    /// Freeze public identities for the selected destinations and jump hosts.
    /// Prefer the exact .pub sidecar; only its absence permits inspection of the
    /// configured OpenSSH header, clear ECDSA PEM's embedded public point, or
    /// bounded two-prime RSA PEM's embedded public modulus and exponent.
    /// An explicitly configured
    /// .pub reference never authorizes reading a sibling private file.
    ///
    /// This performs no unlock, KDF, agent query or private-key approval. The
    /// container fallback returns only its public blob; full private-derived
    /// identity validation remains mandatory when a user later includes a key.
    /// A malformed .pub or unsupported private container remains unavailable in
    /// the affected route's findings; other selected identities can still export.
    /// No unavailable source is replaced. Unsafe or unreadable files fail closed.
    public func loadPublicIdentityFiles(for selectedAliases: [String],
        homeDirectory: URL = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)) throws -> PublicIdentitySnapshot {
        guard homeDirectory.isFileURL else { throw FTError.malformed("ssh.identity.reference") }
        let home = ConfigurationParser.physicalURL(homeDirectory, isDirectory: true) ?? homeDirectory.standardizedFileURL
        var result: [String: PublicIdentitySnapshot.File] = [:], bytes = 0
        func read(_ url: URL) throws -> Data? {
            #if os(macOS) || os(iOS)
            let access = url.startAccessingSecurityScopedResource()
            defer { if access { url.stopAccessingSecurityScopedResource() } }
            #endif
            let data = try Self.readLocalSourceFile(url,
                remaining: min(FTLimit.key, Self.maximumSourceBytes - bytes), site: "ssh.identity")
            if let data { bytes += data.count }
            return data
        }
        for reference in try identityFileReferences(for: selectedAliases) {
            try Task.checkCancellation()
            guard !reference.split(separator: "/").contains("..") else { throw FTError.unsupported("ssh.identity.reference") }
            let identity = reference.hasPrefix("~/") ? home.appendingPathComponent(String(reference.dropFirst(2)))
                : URL(fileURLWithPath: reference)
            let explicitlyPublic = identity.pathExtension == "pub"
            let sidecar = explicitlyPublic ? identity : identity.appendingPathExtension("pub")
            if let data = try read(sidecar) {
                if let key = try? Self.publicKey(data) { result[reference] = .present(key.blob) }
                else { result[reference] = .unavailable }
            } else if !explicitlyPublic, var pem = try read(identity) {
                defer { pem.resetBytes(in: 0..<pem.count) }
                if let source = try? OpenSSHSourceKey(pem: pem) { result[reference] = .present(source.publicBlob) }
                else if let blob = try? LegacyRSASourceKey.embeddedPublicBlob(pem: pem) {
                    result[reference] = .present(blob)
                }
                else if let source = try? LegacyECDSASourceKey(pem: pem), let blob = source.embeddedPublicBlob {
                    result[reference] = .present(blob)
                }
                else { result[reference] = .unavailable }
            } else { result[reference] = .missing }
        }
        try Task.checkCancellation()
        return try PublicIdentitySnapshot(files: result)
    }

    /// Effective file lists for just the selected destinations and their jump
    /// graph. First matching assignment wins; none suppresses that whole list.
    /// No path is globbed, no environment/token expression is evaluated, and a
    /// partially supported list is never silently reduced to a usable prefix.
    public func knownHostsFileReferences(for selectedAliases: [String]) throws -> [String] {
        try validateSelection(selectedAliases)
        var seen = Set<String>(), result: [String] = [], budget = MatchBudget()
        for route in try plan(selectedAliases, budget: &budget) {
            var problems: [Problem] = []
            for reference in Self.knownHostsReferences(route.resolution.options, problems: &problems) {
                if seen.insert(reference).inserted { result.append(reference) }
            }
        }
        guard result.count <= Self.maximumKnownHostsFiles else { throw FTError.limit("ssh.known_hosts.files") }
        return result
    }

    /// Read each selected public file reference once. A private key, process, agent,
    /// DNS lookup or network service is never consulted. Unreadable/symlink/unsafe
    /// sources keep their affected routes inactive; unrelated routes can export.
    public func loadKnownHostFiles(for selectedAliases: [String],
        homeDirectory: URL = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)) throws -> KnownHostsSnapshot {
        guard homeDirectory.isFileURL else { throw FTError.malformed("ssh.known_hosts.reference") }
        let home = ConfigurationParser.physicalURL(homeDirectory, isDirectory: true) ?? homeDirectory.standardizedFileURL
        var files: [String: KnownHostsSnapshot.File] = [:], bytes = 0
        for reference in try knownHostsFileReferences(for: selectedAliases) {
            try Task.checkCancellation()
            var url = reference.hasPrefix("~/") ? home.appendingPathComponent(String(reference.dropFirst(2)))
                : URL(fileURLWithPath: reference)
            #if os(macOS) || os(iOS)
            // Darwin's OS-owned /etc alias is the documented global default.
            // Map only this fixed prefix; arbitrary source symlinks stay refused.
            if reference.hasPrefix("/etc/") { url = URL(fileURLWithPath: "/private" + reference) }
            let access = url.startAccessingSecurityScopedResource()
            defer { if access { url.stopAccessingSecurityScopedResource() } }
            #endif
            do {
                if let data = try Self.readLocalSourceFile(url, remaining: Self.maximumSourceBytes - bytes, site: "ssh.known_hosts") {
                    files[reference] = .present(data); bytes += data.count
                } else { files[reference] = .missing }
            } catch is CancellationError { throw CancellationError() }
            catch let error as FTError {
                if case .limit = error { throw error }
                files[reference] = .unavailable
            } catch { files[reference] = .unavailable }
        }
        return try KnownHostsSnapshot(files: files)
    }

    /// First matching RevokedHostKeys assignment, including every selected
    /// destination and expanded jump. A malformed list contributes no prefix.
    public func hostRevocationFileReferences(for selectedAliases: [String]) throws -> [String] {
        try validateSelection(selectedAliases)
        var seen = Set<String>(), result: [String] = [], budget = MatchBudget()
        for route in try plan(selectedAliases, budget: &budget) {
            var problems: [Problem] = []
            for reference in Self.hostRevocationReferences(route.resolution.options, problems: &problems) {
                if seen.insert(reference).inserted { result.append(reference) }
            }
        }
        guard result.count <= Self.maximumKnownHostsFiles else { throw FTError.limit("ssh.revocation.files") }
        return result
    }

    /// Freeze complete, bounded regular files without parsing binary KRLs as
    /// UTF-8. The same ownership, symlink and mutation checks as public trust
    /// files apply. No private sibling, command or network source is consulted.
    public func loadHostRevocationFiles(for selectedAliases: [String],
        homeDirectory: URL = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)) throws -> HostRevocationSnapshot {
        guard homeDirectory.isFileURL else { throw FTError.malformed("ssh.revocation.reference") }
        let home = ConfigurationParser.physicalURL(homeDirectory, isDirectory: true) ?? homeDirectory.standardizedFileURL
        var files: [String: HostRevocationSnapshot.File] = [:], bytes = 0
        for reference in try hostRevocationFileReferences(for: selectedAliases) {
            try Task.checkCancellation()
            var url = reference.hasPrefix("~/") ? home.appendingPathComponent(String(reference.dropFirst(2)))
                : URL(fileURLWithPath: reference)
            #if os(macOS) || os(iOS)
            if reference.hasPrefix("/etc/") { url = URL(fileURLWithPath: "/private" + reference) }
            let access = url.startAccessingSecurityScopedResource()
            defer { if access { url.stopAccessingSecurityScopedResource() } }
            #endif
            do {
                if let data = try Self.readLocalSourceFile(url, remaining: min(256 * 1024, Self.maximumSourceBytes - bytes),
                                                         site: "ssh.revocation") {
                    files[reference] = .present(data); bytes += data.count
                } else { files[reference] = .missing }
            } catch is CancellationError { throw CancellationError() }
            catch { files[reference] = .unavailable }
        }
        return try HostRevocationSnapshot(files: files)
    }

    private static func readLocalSourceFile(_ url: URL, remaining: Int, site: String) throws -> Data? {
        guard let descriptor = try ConfigurationParser.openLocal(url, directory: false) else { return nil }
        let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
        defer { try? handle.close() }
        var before = stat()
        guard fstat(descriptor, &before) == 0, before.st_mode & S_IFMT == S_IFREG,
              before.st_uid == getuid() || before.st_uid == 0, before.st_mode & 0o022 == 0 else {
            throw FTError.unsupported(site + ".file")
        }
        guard before.st_size >= 0, before.st_size <= remaining else { throw FTError.limit(site + ".bytes") }
        var data = Data()
        while let chunk = try handle.read(upToCount: min(65_536, remaining + 1 - data.count)), !chunk.isEmpty {
            try Task.checkCancellation()
            guard chunk.count <= remaining - data.count else { throw FTError.limit(site + ".bytes") }
            data += chunk
        }
        var after = stat()
        guard fstat(descriptor, &after) == 0, after.st_size == before.st_size, data.count == before.st_size,
              after.st_uid == before.st_uid, after.st_mode == before.st_mode else { throw FTError.stale }
        #if canImport(Darwin)
        guard before.st_mtimespec.tv_sec == after.st_mtimespec.tv_sec, before.st_mtimespec.tv_nsec == after.st_mtimespec.tv_nsec,
              before.st_ctimespec.tv_sec == after.st_ctimespec.tv_sec, before.st_ctimespec.tv_nsec == after.st_ctimespec.tv_nsec else { throw FTError.stale }
        #else
        guard before.st_mtim.tv_sec == after.st_mtim.tv_sec, before.st_mtim.tv_nsec == after.st_mtim.tv_nsec,
              before.st_ctim.tv_sec == after.st_ctim.tv_sec, before.st_ctim.tv_nsec == after.st_ctim.tv_nsec else { throw FTError.stale }
        #endif
        return data
    }

    /// publicKeys maps the exact IdentityFile reference to selected .pub contents
    /// (or a binary SSH public blob). No private material is accepted or emitted.
    /// publicIdentityFiles supplies a frozen inventory with per-reference failure
    /// states instead; unavailable sources keep only their affected routes inert.
    /// knownHostFiles applies only each route's actual effective file lists.
    /// The original knownHosts input remains a deliberately partial single
    /// source; it cannot satisfy an explicit User/GlobalKnownHostsFile policy.
    public func export<C: AirGapCryptography>(aliases selectedAliases: [String], workspaceName: String,
                                              defaultUser: String, publicKeys: [String: Data] = [:],
                                              publicIdentityFiles: PublicIdentitySnapshot? = nil,
                                              publicCertificateFiles: PublicCertificateSnapshot? = nil,
                                              knownHosts: Data? = nil, knownHostFiles: KnownHostsSnapshot? = nil,
                                              hostRevocationFiles: HostRevocationSnapshot? = nil,
                                              registry: inout SSHWorkspaceRegistry,
                                              using crypto: C) throws -> SSHWorkspaceExport {
        try validateSelection(selectedAliases)
        guard !workspaceName.isEmpty, workspaceName.utf8.count <= FTLimit.text,
              Self.validUser(defaultUser) else { throw FTError.malformed("ssh.export_name_or_user") }
        try registry.validate()
        guard publicKeys.count <= 256 else { throw FTError.limit("ssh.public_keys") }
        guard publicIdentityFiles == nil || publicKeys.isEmpty else { throw FTError.malformed("ssh.identity.ambiguous_sources") }
        var selectedPublicKeys = publicKeys, unavailableIdentities = Set<String>()
        if let publicIdentityFiles {
            let expected = Set(try identityFileReferences(for: selectedAliases))
            guard Set(publicIdentityFiles.files.keys).isSubset(of: expected) else { throw FTError.malformed("ssh.identity.unselected_source") }
            for (reference, file) in publicIdentityFiles.files {
                switch file {
                case .present(let data): selectedPublicKeys[reference] = data
                case .unavailable: unavailableIdentities.insert(reference)
                case .missing: break
                }
            }
        }
        var selectedCertificates: [String: SSHUserCertificate] = [:]
        if let publicCertificateFiles {
            let expected = Set(try certificateFileReferences(for: selectedAliases))
            guard Set(publicCertificateFiles.files.keys).isSubset(of: expected) else { throw FTError.malformed("ssh.certificate.unselected_source") }
            for (reference, file) in publicCertificateFiles.files {
                try Task.checkCancellation()
                if case .present(let data) = file { selectedCertificates[reference] = try Self.userCertificate(data) }
            }
        }
        if let knownHosts, knownHosts.count > Self.maximumSourceBytes { throw FTError.limit("ssh.known_hosts.bytes") }
        guard knownHosts == nil || knownHostFiles == nil else { throw FTError.malformed("ssh.known_hosts.ambiguous_sources") }
        var knownByFile: [String: (entries: [KnownHost], problems: [Problem])] = [:]
        if let knownHostFiles {
            let expected = Set(try knownHostsFileReferences(for: selectedAliases))
            guard Set(knownHostFiles.files.keys).isSubset(of: expected) else { throw FTError.malformed("ssh.known_hosts.unselected_source") }
            for (reference, file) in knownHostFiles.files {
                if case .present(let data) = file { knownByFile[reference] = try Self.knownHosts(data) }
            }
        }
        var revocationsByFile: [String: WorkspaceHostRevocationSource] = [:]
        if let hostRevocationFiles {
            let expected = Set(try hostRevocationFileReferences(for: selectedAliases))
            guard Set(hostRevocationFiles.files.keys).isSubset(of: expected) else {
                throw FTError.malformed("ssh.revocation.unselected_source")
            }
            for (reference, file) in hostRevocationFiles.files {
                try Task.checkCancellation()
                if case .present(let data) = file {
                    // A malformed configured source blocks its exact routes;
                    // it cannot turn a valid sibling file into a partial list.
                    do { revocationsByFile[reference] = try SSHRevokedHostKeys.parse(data: data) }
                    catch is CancellationError { throw CancellationError() }
                    catch { continue }
                }
            }
        }
        var sourceBytes = Data("FrankenTerm/SSHWorkspaceSource/v1\0".utf8)
        sourceBytes.appendBE(UInt64(configuration.count), bytes: 4); sourceBytes += configuration
        if let knownHostFiles {
            sourceBytes += Data("file-scoped-known-hosts/v1\0".utf8)
            sourceBytes.appendBE(UInt64(knownHostFiles.files.count), bytes: 4)
            for reference in knownHostFiles.files.keys.sorted() {
                guard let file = knownHostFiles.files[reference] else { throw FTError.stale }
                sourceBytes.appendBE(UInt64(reference.utf8.count), bytes: 4); sourceBytes += Data(reference.utf8)
                switch file {
                case .present(let data):
                    sourceBytes.append(1); sourceBytes.appendBE(UInt64(data.count), bytes: 4); sourceBytes += data
                case .missing: sourceBytes.append(2)
                case .unavailable: sourceBytes.append(3)
                }
            }
        } else {
            sourceBytes.appendBE(UInt64(knownHosts?.count ?? 0), bytes: 4)
            if let knownHosts { sourceBytes += knownHosts }
        }
        if let publicIdentityFiles {
            sourceBytes += Data("file-scoped-public-identities/v1\0".utf8)
            sourceBytes.appendBE(UInt64(publicIdentityFiles.files.count), bytes: 4)
            for reference in publicIdentityFiles.files.keys.sorted() {
                guard let file = publicIdentityFiles.files[reference] else { throw FTError.stale }
                sourceBytes.appendBE(UInt64(reference.utf8.count), bytes: 4); sourceBytes += Data(reference.utf8)
                switch file {
                case .present(let data):
                    sourceBytes.append(1); sourceBytes.appendBE(UInt64(data.count), bytes: 4); sourceBytes += data
                case .missing: sourceBytes.append(2)
                case .unavailable: sourceBytes.append(3)
                }
                guard sourceBytes.count <= FTLimit.archive else { throw FTError.limit("ssh.source_snapshot") }
            }
        } else {
            for reference in publicKeys.keys.sorted() {
                guard let bytes = publicKeys[reference], reference.utf8.count <= FTLimit.text,
                      bytes.count <= FTLimit.key else { throw FTError.limit("ssh.public_key") }
                sourceBytes.appendBE(UInt64(reference.utf8.count), bytes: 4); sourceBytes += Data(reference.utf8)
                sourceBytes.appendBE(UInt64(bytes.count), bytes: 4); sourceBytes += bytes
                guard sourceBytes.count <= FTLimit.archive else { throw FTError.limit("ssh.source_snapshot") }
            }
        }
        if let publicCertificateFiles {
            sourceBytes += Data("file-scoped-user-certificates/v1\0".utf8)
            sourceBytes.appendBE(UInt64(publicCertificateFiles.files.count), bytes: 4)
            for reference in publicCertificateFiles.files.keys.sorted() {
                guard let file = publicCertificateFiles.files[reference] else { throw FTError.stale }
                sourceBytes.appendBE(UInt64(reference.utf8.count), bytes: 4); sourceBytes += Data(reference.utf8)
                switch file {
                case .present(let data):
                    sourceBytes.append(1); sourceBytes.appendBE(UInt64(data.count), bytes: 4); sourceBytes += data
                case .missing: sourceBytes.append(2)
                case .unavailable: sourceBytes.append(3)
                }
                guard sourceBytes.count <= FTLimit.archive else { throw FTError.limit("ssh.source_snapshot") }
            }
        }
        if let hostRevocationFiles {
            sourceBytes += Data("file-scoped-host-revocations/v1\0".utf8)
            sourceBytes.appendBE(UInt64(hostRevocationFiles.files.count), bytes: 4)
            for reference in hostRevocationFiles.files.keys.sorted() {
                guard let file = hostRevocationFiles.files[reference] else { throw FTError.stale }
                sourceBytes.appendBE(UInt64(reference.utf8.count), bytes: 4); sourceBytes += Data(reference.utf8)
                switch file {
                case .present(let data):
                    sourceBytes.append(1); sourceBytes.appendBE(UInt64(data.count), bytes: 4); sourceBytes += data
                case .missing: sourceBytes.append(2)
                case .unavailable: sourceBytes.append(3)
                }
                guard sourceBytes.count <= FTLimit.archive else { throw FTError.limit("ssh.source_snapshot") }
            }
        }
        guard sourceBytes.count <= FTLimit.archive else { throw FTError.limit("ssh.source_snapshot") }
        let revision = crypto.sha256(sourceBytes).ftHex.lowercased()
        let legacyKnown = try Self.knownHosts(knownHosts)
        var workingRegistry = registry, budget = MatchBudget()
        let planned = try plan(selectedAliases, budget: &budget)
        var routeIDs: [RouteKey: String] = [:]
        for item in planned { routeIDs[item.key] = try workingRegistry.id(item.key.registryKind, item.key.target.registrySource) }
        var routes: [JSONValue] = [], machines: [JSONValue] = [], trusts: [JSONValue] = []
        var credentials: [JSONValue] = [], order: [JSONValue] = []
        var revocationSources: [String: WorkspaceHostRevocationSource] = [:]
        var emittedCredentials = Set<String>(), emittedTrusts = Set<String>(), references: [String: String] = [:]
        var portability = [AirGapArchive.Portability(entityID: registry.workspaceID, setting: "ssh_config.source_scope", disposition: 0,
            reason: "Created from the selected SSH configuration and supplied public identities, explicit user certificates, known-hosts data, and frozen RevokedHostKeys sources. System configuration, agent inventory, live terminal themes, and implicit certificate files were not captured. Review this explicit route configuration before connecting.")]

        for item in planned {
            let alias = item.key.target.alias
            guard let routeID = routeIDs[item.key] else { throw FTError.stale }
            // A user override does not change host identity. An explicit port
            // does: never reuse one alias's trust record for two SSH endpoints.
            let trustID = try workingRegistry.id(item.key.target.port == nil ? "trust" : "trust_port",
                                                 item.key.target.trustRegistrySource)
            var resolved = item.resolution
            let revocationReferences = Self.hostRevocationReferences(resolved.options, problems: &resolved.problems)
            var routeRevocations: [WorkspaceHostRevocationSource] = []
            var revocationFilesComplete = true
            for reference in revocationReferences {
                if let source = revocationsByFile[reference] { routeRevocations.append(source) }
                else { revocationFilesComplete = false }
            }
            if !revocationFilesComplete {
                routeRevocations = []
                resolved.problems.append(Problem("revokedhostkeys", "An effective RevokedHostKeys source is missing, unavailable, malformed or unsupported. The complete revocation policy remains required; this route cannot authenticate."))
            }
            var known = (entries: [KnownHost](), problems: [Problem]())
            if let knownHostFiles {
                let references = Self.knownHostsReferences(resolved.options, problems: &resolved.problems)
                for reference in references {
                    switch knownHostFiles.files[reference] {
                    case .present:
                        guard let parsed = knownByFile[reference] else { throw FTError.stale }
                        known.entries += parsed.entries; known.problems += parsed.problems
                    case .missing: break
                    case .unavailable, nil:
                        resolved.problems.append(Problem("known_hosts", "An effective known-hosts source could not be read safely or was not supplied. Its positive trust and revocations remain unresolved; this route cannot authenticate."))
                    }
                }
            } else {
                let explicit = ["userknownhostsfile", "globalknownhostsfile"].filter { resolved.options[$0] != nil }
                if explicit.isEmpty { known = legacyKnown }
                for keyword in explicit {
                    resolved.problems.append(Problem(keyword, "This route selects its own known-hosts file policy. Supply a file-scoped trust snapshot; a pooled file cannot establish which keys and revocations apply."))
                }
            }
            let requestedHost = resolved.options["hostname"]?.first ?? alias
            let host: String
            let sourceHost: String
            if let normalized = try? WorkspaceDocument.host(requestedHost) {
                host = normalized
                sourceHost = try Self.sourceLookupHost(requestedHost)
            }
            else {
                resolved.problems.append(Problem("hostname", "The effective endpoint requires unsupported expansion or normalization. The displayed alias is an inactive placeholder."))
                host = (try? WorkspaceDocument.host(alias)) ?? "unresolved.invalid"
                sourceHost = host
            }
            var port: UInt16 = 22
            if let value = resolved.options["port"]?.first {
                if let number = UInt64(value), let valid = try? WorkspaceDocument.port(number) { port = valid }
                else { resolved.problems.append(Problem("port", "The configured port is invalid or unresolved; the route remains inactive.")) }
            }
            var user = resolved.options["user"]?.first ?? defaultUser
            if !Self.validUser(user) || user.contains("%") || user.contains("$") {
                resolved.problems.append(Problem("user", "The account name requires unresolved expansion; the route remains inactive.")); user = defaultUser
            }
            var hostKeyAlias: String?, sourceKeyAlias: String?
            if let values = resolved.options["hostkeyalias"] {
                if values.count == 1, let value = values.first, let normalized = try? WorkspaceDocument.host(value) {
                    hostKeyAlias = normalized
                    sourceKeyAlias = Self.asciiLowercase(value)
                } else {
                    resolved.problems.append(Problem("hostkeyalias", "The host-key lookup alias is unresolved or cannot be represented by the mobile trust policy."))
                }
            }
            let methods = Self.authentication(resolved.options, problems: &resolved.problems)
            var rawCandidates: [CredentialCandidate] = [], rawBlobs = Set<Data>()
            for reference in resolved.identities {
                guard Self.localReference(reference) else {
                    resolved.problems.append(Problem("identityfile", "An identity reference requires unsupported token, environment, relative-path, or home-directory resolution.")); continue
                }
                if unavailableIdentities.contains(reference) {
                    resolved.problems.append(Problem("identityfile", "A configured identity could not be recovered from its public file or the supported OpenSSH container profile. Its identity remains unresolved; no alternative key was substituted.")); continue
                }
                guard let data = selectedPublicKeys[reference] else {
                    resolved.problems.append(Problem("identityfile", "A referenced public identity was not supplied. No filename-based or agent identity was substituted.", required: false)); continue
                }
                guard let key = try? Self.publicKey(data) else {
                    resolved.problems.append(Problem("identityfile", "A supplied public identity is malformed or uses an unsupported key encoding. No partial identity was imported.")); continue
                }
                if rawBlobs.insert(key.blob).inserted {
                    rawCandidates.append(CredentialCandidate(key: key, certificate: nil, reference: reference))
                }
                let supportedRSA = key.algorithm == "ssh-rsa" && (try? SSHPublicIdentity(blob: key.blob)) != nil
                if key.algorithm != "ssh-ed25519" && !supportedRSA && !SSHECDSACurve.allCases.contains(where: { $0.algorithm == key.algorithm }) {
                    resolved.problems.append(Problem("private_key_format", "This public identity was preserved, but its private-key profile or size is not supported by this build's optical exporter.", required: false))
                }
            }
            // OpenSSH tries configured certificates first, then the separately
            // configured raw identities. A certificate never invents a raw-key
            // fallback or authorizes a guessed private filename.
            var candidates: [CredentialCandidate] = [], certificateBlobs = Set<Data>()
            for reference in resolved.certificates {
                guard Self.localReference(reference) else {
                    resolved.problems.append(Problem("certificatefile", "A certificate reference requires unsupported token, environment, relative-path, or home-directory resolution.")); continue
                }
                guard let certificate = selectedCertificates[reference] else {
                    resolved.problems.append(Problem("certificatefile", "An explicitly configured user certificate is missing, unreadable, malformed, or was not supplied. Its authentication policy remains unresolved; raw-key fallback cannot bypass it.")); continue
                }
                guard certificateBlobs.insert(certificate.blob).inserted else { continue }
                let key = PublicKey(algorithm: certificate.subject.algorithm, blob: certificate.subject.blob)
                let privateReference = rawCandidates.first(where: { $0.key.blob == key.blob })?.reference
                candidates.append(CredentialCandidate(key: key, certificate: certificate, reference: privateReference))
            }
            candidates += rawCandidates
            if candidates.count > 8 {
                candidates = []
                resolved.problems.append(Problem("authentication_candidates", "The combined certificate and raw-key policy exceeds the eight-candidate limit. No partial prefix was exported; select a smaller explicit identity policy."))
            }
            var credentialIDs: [JSONValue] = []
            for candidate in candidates {
                let fingerprint = candidate.key.fingerprint(using: crypto)
                let credentialID: String
                if let certificate = candidate.certificate {
                    credentialID = try workingRegistry.id("credential_certificate", certificate.fingerprint)
                } else {
                    credentialID = try workingRegistry.id("credential", candidate.key.algorithm + ":" + fingerprint)
                }
                credentialIDs.append(.string(credentialID))
                if emittedCredentials.insert(credentialID).inserted {
                    var credential: [String: JSONValue] = ["id": .string(credentialID), "algorithm": .string(candidate.key.algorithm),
                        "public_fingerprint": .string(fingerprint), "requirement": .string("matching_private_key"),
                        "private_material": .string("not_included")]
                    if let certificate = candidate.certificate {
                        credential["user_certificate"] = .string(certificate.blob.base64EncodedString())
                        credential["required_capabilities"] = .array([.string(WorkspaceDocument.userCertificateCapability)])
                    }
                    credentials.append(.object(credential))
                }
                if references[credentialID] == nil, let reference = candidate.reference { references[credentialID] = reference }
            }
            if credentialIDs.isEmpty && methods.contains("publickey") {
                resolved.problems.append(Problem("credentials", "No public-key candidate is available for this route. Supply a matching supported identity or deliberately configure an allowed interactive authentication method.", required: false))
            }
            var pins: [JSONValue] = [], authorities: [JSONValue] = [], revoked: [JSONValue] = []
            // OpenSSH uses an explicit HostKeyAlias verbatim instead of the
            // normal host/port lookup name, including at nonstandard ports.
            let lookup = sourceKeyAlias ?? (port == 22 ? sourceHost : "[\(sourceHost)]:\(port)")
            let canonicalLookup = hostKeyAlias ?? (port == 22 ? host : "[\(host)]:\(port)")
            for problem in known.problems { resolved.problems.append(problem) }
            for entry in known.entries {
                let sourceMatches = try Self.knownHostMatches(lookup, names: entry.names, budget: &budget, using: crypto)
                // Normalizing a hostname for the mobile model cannot erase a
                // source-side denial. Positive pins and CAs still need the
                // original lookup; an alternate spelling cannot broaden trust.
                let denial = !entry.marker.isEmpty && entry.marker != "@cert-authority"
                let canonicalMatches = sourceMatches || lookup == canonicalLookup || !denial ? sourceMatches
                    : try Self.knownHostMatches(canonicalLookup, names: entry.names, budget: &budget, using: crypto)
                guard sourceMatches || (denial && canonicalMatches) else { continue }
                guard let key = entry.key else {
                    resolved.problems.append(Problem("known_hosts", "A matching known-hosts record has an invalid or unsupported public key. Trust cannot be reconstructed completely.")); continue
                }
                let identity = JSONValue.object(["algorithm": .string(key.algorithm), "fingerprint": .string(key.fingerprint(using: crypto))])
                switch entry.marker {
                case "": if !pins.contains(identity) { pins.append(identity) }
                case "@revoked": if !revoked.contains(identity) { revoked.append(identity) }
                case "@cert-authority": if !authorities.contains(identity) { authorities.append(identity) }
                default:
                    resolved.problems.append(Problem("known_hosts_marker", "A matching known-hosts marker is unsupported; the route remains inactive."))
                }
            }
            if pins.isEmpty && authorities.isEmpty {
                resolved.problems.append(Problem("host_trust", "No matching host-key pin or certificate authority was supplied. The machine will await explicit host verification before authentication.", required: false))
            }
            let problems = Self.merged(resolved.problems)
            for problem in problems {
                portability.append(AirGapArchive.Portability(entityID: routeID, setting: "ssh_config." + problem.setting,
                    disposition: problem.required ? 1 : 0, reason: problem.reason))
            }
            guard portability.count <= 1024 else { throw FTError.limit("ssh.portability") }
            let jumps = try item.jumps.map { key -> JSONValue in
                guard let id = routeIDs[key] else { throw FTError.stale }
                return .string(id)
            }
            var route: [String: JSONValue] = ["id": .string(routeID), "mode": .string("direct_ssh"),
                "host": .string(sourceHost), "port": .number(String(port)), "user": .string(user), "credential_refs": .array(credentialIDs),
                "authentication_methods": .array(methods.map(JSONValue.string)), "host_trust_ref": .string(trustID), "jump_routes": .array(jumps)]
            if item.key.context == .destination { route["session_creation"] = .string("on_select") }
            var routeCapabilities: [JSONValue] = []
            if let values = resolved.options["pubkeyacceptedalgorithms"],
               case .allowlist(let algorithms) = Self.hostAlgorithmSelection(values, certificateAuthority: false) {
                route["pubkey_accepted_algorithms"] = .array(algorithms.map(JSONValue.string))
                routeCapabilities.append(.string(WorkspaceDocument.publicKeyAlgorithmPolicyCapability))
            }
            if problems.contains(where: \.required) { routeCapabilities.append(.string("ssh_config.unresolved_policy")) }
            if !routeCapabilities.isEmpty { route["required_capabilities"] = .array(routeCapabilities) }
            // The parser canonicalizes endpoint identity and denial scopes.
            // Certificate principals retain OpenSSH's effective spelling,
            // including a trailing dot. OpenSSH lowercases the configured
            // HostKeyAlias before comparing it to the signed principal.
            if let sourceKeyAlias { route["host_key_alias"] = .string(sourceKeyAlias) }
            routes.append(.object(route))
            var trust: [String: JSONValue] = ["id": .string(trustID), "host": .string(sourceHost), "port": .number(String(port)),
                "claimed_source": .string("selected_known_hosts"), "pins": .array(pins), "revoked_keys": .array(revoked)]
            var trustCapabilities: [JSONValue] = []
            if !routeRevocations.isEmpty {
                var seen = Set<String>()
                let ids = routeRevocations.filter { seen.insert($0.id).inserted }.map { source -> JSONValue in
                    revocationSources[source.id] = source
                    return .string(source.id)
                }
                trust["revocation_source_refs"] = .array(ids)
                trustCapabilities.append(.string(WorkspaceDocument.hostRevocationCapability))
            }
            if !authorities.isEmpty {
                trust["certificate_authorities"] = .array(authorities)
                trustCapabilities.append(.string(WorkspaceDocument.hostCertificateCapability))
            }
            for (keyword, field) in [("hostkeyalgorithms", "host_key_algorithms"),
                                     ("casignaturealgorithms", "ca_signature_algorithms")] {
                if let arguments = resolved.options[keyword],
                   case let .allowlist(algorithms) = Self.hostAlgorithmSelection(arguments, certificateAuthority: keyword == "casignaturealgorithms") {
                    trust[field] = .array(algorithms.map(JSONValue.string))
                    let capability = JSONValue.string(WorkspaceDocument.hostAlgorithmPolicyCapability)
                    if !trustCapabilities.contains(capability) { trustCapabilities.append(capability) }
                }
            }
            for (keyword, field) in [("kexalgorithms", "kex_algorithms"), ("ciphers", "ciphers"), ("macs", "macs")] {
                if let arguments = resolved.options[keyword],
                   case let .allowlist(algorithms) = Self.transportAlgorithmSelection(arguments, keyword: keyword) {
                    trust[field] = .array(algorithms.map(JSONValue.string))
                    let capability = JSONValue.string(WorkspaceDocument.transportAlgorithmPolicyCapability)
                    if !trustCapabilities.contains(capability) { trustCapabilities.append(capability) }
                }
            }
            if problems.contains(where: {
                ["revokedhostkeys", "hostkeyalgorithms", "casignaturealgorithms", "kexalgorithms", "ciphers", "macs"]
                    .contains($0.setting) && $0.required
            }) {
                // This incomplete negative policy belongs to the canonical
                // host identity. Dropping its route or selecting another alias
                // must not make the same endpoint eligible for authentication.
                trustCapabilities.append(.string("ssh_config.unresolved_policy"))
            }
            if !trustCapabilities.isEmpty { trust["required_capabilities"] = .array(trustCapabilities) }
            if let sourceKeyAlias { trust["host_key_alias"] = .string(sourceKeyAlias) }
            if emittedTrusts.insert(trustID).inserted { trusts.append(.object(trust)) }
            if item.key.context == .destination {
                let machineID = try workingRegistry.id("machine", alias)
                // Every machine signs in once the workspace opens, so switching
                // to one is instant; its terminal still opens only when chosen.
                machines.append(.object(["id": .string(machineID), "name": .string(alias), "theme_ref": .string(registry.themeID),
                    "route_refs": .array([.string(routeID)]), "preferred_route_ref": .string(routeID), "auto_connect": .boolean(true),
                    "pane_selection": .string("last_surviving")]))
                order.append(.string(machineID))
            }
        }
        guard let first = order.first else { throw FTError.malformed("ssh.selection") }
        var root = JSONValue.object(["format": .string("ftworkspace"), "version": .number("1"), "bundle_id": .string(UUID().uuidString),
            "source": .object(["exporter_id": .string(registry.exporterID), "kind": .string("ssh_config"), "configuration_revision": .string(revision)]),
            "required_capabilities": .array([]), "workspace": .object([
                "id": .string(registry.workspaceID), "name": .string(workspaceName),
                "groups": .array([.object(["id": .string(registry.groupID), "name": .string(workspaceName), "machine_order": .array(order), "auto_connect": .boolean(true)])]),
                "machines": .array(machines), "routes": .array(routes), "credentials": .array(credentials), "host_trust": .array(trusts),
                "themes": .array([Self.theme(id: registry.themeID)]),
                "preferences": .object(["initial_group_ref": .string(registry.groupID), "initial_machine_ref": first, "connect_on_open": .boolean(true)])])])
        if !revocationSources.isEmpty {
            var fields = try root.object(), workspace = try fields.required("workspace").object()
            workspace["host_revocation_sources"] = .array(revocationSources.keys.sorted().compactMap { revocationSources[$0]?.json })
            fields["workspace"] = .object(workspace); root = .object(fields)
        }
        let workspace = try WorkspaceDocument(data: StrictJSON.encode(root))
        // This also checks reference validity, duplicate findings, and the exact
        // archive metadata profile before the caller receives a usable snapshot.
        _ = try AirGapArchive(workspace: workspace, keys: [], portability: portability, using: crypto)
        registry = workingRegistry
        return SSHWorkspaceExport(workspace: workspace, portability: portability, identityReferences: references)
    }

    private func validateSelection(_ selected: [String]) throws {
        guard !selected.isEmpty, selected.count <= 128, Set(selected).count == selected.count,
              selected.allSatisfy(Set(aliases).contains) else { throw FTError.malformed("ssh.selection") }
    }

    /// Resolve OpenSSH's ordered ProxyJump semantics without invoking ssh or a
    /// shell. In ssh.c, the last listed jump is passed the preceding list with
    /// `-J`, overriding that jump's configured proxy. Only the first listed jump
    /// inherits its own configured ProxyJump, which may add an earlier prefix.
    /// Flatten before publishing so every transit record supplies only endpoint,
    /// authentication and trust, with no shell or independent nested-hop action.
    private func plan(_ selected: [String], budget: inout MatchBudget) throws -> [PlannedRoute] {
        var cache: [String: Resolution] = [:]
        func resolved(_ target: RouteTarget) throws -> Resolution {
            let base: Resolution
            if let value = cache[target.alias] { base = value }
            else {
                base = try resolve(target.alias, budget: &budget)
                cache[target.alias] = base
            }
            var options = base.options
            if let user = target.user { options["user"] = [user] }
            if let port = target.port { options["port"] = [String(port)] }
            return Resolution(options: options, identities: base.identities, certificates: base.certificates, problems: base.problems)
        }
        func expand(_ target: RouteTarget, path: Set<String>, remaining: Int) throws -> [RouteTarget] {
            guard !path.contains(target.cycleIdentity) else { throw JumpFailure.cycle }
            guard let values = try resolved(target).options["proxyjump"] else { return [] }
            if values.count == 1, values[0].lowercased() == "none" { return [] }
            guard values.count == 1 else { throw JumpFailure.unsupported }
            let entries = values[0].split(separator: ",", omittingEmptySubsequences: false)
            guard entries.count <= remaining else { throw JumpFailure.depth }
            let hops = try entries.map { try Self.jumpTarget(String($0)) }
            let names = hops.map(\.cycleIdentity)
            guard Set(names).count == names.count, !names.contains(target.cycleIdentity),
                  !names.contains(where: path.contains) else { throw JumpFailure.cycle }
            guard let first = hops.first else { throw JumpFailure.unsupported }
            let prefix = try expand(first, path: path.union([target.cycleIdentity]), remaining: remaining - hops.count)
            let chain = prefix + hops
            guard Set(chain.map(\.cycleIdentity)).count == chain.count else { throw JumpFailure.cycle }
            return chain
        }
        var destinations: [PlannedRoute] = [], transit: [PlannedRoute] = [], retained = Set<RouteKey>()
        for alias in selected {
            let target = RouteTarget(alias: alias)
            var root = try resolved(target)
            let chain: [RouteTarget]
            do { chain = try expand(target, path: [], remaining: Self.maximumExpandedJumpHosts) }
            catch let failure as JumpFailure { root.problems.append(failure.problem); chain = [] }
            var jumps: [RouteKey] = []
            for (index, hop) in chain.enumerated() {
                let key = RouteKey(target: hop, context: index == 0 ? .firstHop : .followingHop)
                jumps.append(key)
                guard retained.insert(key).inserted else { continue }
                var policy = try resolved(hop)
                if index > 0 {
                    // The explicit earlier prefix replaces this otherwise
                    // configured ProxyCommand; no command is executed.
                    policy.problems.removeAll { $0.setting == "proxycommand" }
                }
                transit.append(PlannedRoute(key: key, resolution: policy, jumps: []))
                guard selected.count + transit.count <= 256 else { throw FTError.limit("ssh.routes") }
            }
            destinations.append(PlannedRoute(key: RouteKey(target: target, context: .destination), resolution: root, jumps: jumps))
        }
        return destinations + transit
    }

    /// Bounded static subset of OpenSSH's parse_user_host_port. Brackets are
    /// syntax, not part of the Host lookup; user and port become per-hop -l/-p
    /// overrides. Never expand tokens, interpret an URI, or run a command.
    private static func jumpTarget(_ value: String) throws -> RouteTarget {
        guard !value.isEmpty, value.utf8.count <= FTLimit.text,
              !value.unicodeScalars.contains(where: { $0.value <= 32 || $0.value == 127 }),
              value.rangeOfCharacter(from: CharacterSet(charactersIn: "/\\%$`\"';&|<>!?*{}()")) == nil else {
            throw JumpFailure.unsupported
        }
        var hostAndPort = value, user: String?
        // OpenSSH splits on the last @ so account names can contain an @.
        if let separator = value.lastIndex(of: "@") {
            let account = String(value[..<separator])
            guard validUser(account), !account.contains(":"), !account.contains("["), !account.contains("]") else {
                throw JumpFailure.unsupported
            }
            user = account; hostAndPort = String(value[value.index(after: separator)...])
        }
        let host: String, portText: String?
        if hostAndPort.first == "[" {
            guard let closing = hostAndPort.firstIndex(of: "]") else { throw JumpFailure.unsupported }
            host = String(hostAndPort[hostAndPort.index(after: hostAndPort.startIndex)..<closing])
            guard host.contains(":"), (try? WorkspaceDocument.host(host)) != nil else { throw JumpFailure.unsupported }
            let suffix = hostAndPort[hostAndPort.index(after: closing)...]
            guard suffix.isEmpty || suffix.first == ":" else { throw JumpFailure.unsupported }
            portText = suffix.isEmpty ? nil : String(suffix.dropFirst())
        } else {
            let fields = hostAndPort.split(separator: ":", omittingEmptySubsequences: false)
            guard fields.count <= 2, let first = fields.first else { throw JumpFailure.unsupported }
            host = String(first)
            guard host.utf8.allSatisfy({
                (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || [45, 46, 95].contains($0)
            }) else { throw JumpFailure.unsupported }
            portText = fields.count == 2 ? String(fields[1]) : nil
        }
        guard !host.isEmpty, host.utf8.count <= 253, !host.hasPrefix("-"), host.lowercased() != "none" else {
            throw JumpFailure.unsupported
        }
        var port: UInt16?
        if let portText, !portText.isEmpty {
            guard portText.utf8.allSatisfy({ (48...57).contains($0) }), let number = UInt64(portText),
                  let checked = try? WorkspaceDocument.port(number) else { throw JumpFailure.unsupported }
            port = checked
        }
        return RouteTarget(alias: host, user: user, port: port)
    }

    private func resolve(_ alias: String, budget: inout MatchBudget) throws -> Resolution {
        var options: [String: [String]] = [:], identities: [String] = [], certificates: [String] = [], problems = globalProblems
        var selectedProxy = false, hasIdentityFile = false
        var matchedSections: [Int: Bool] = [:]
        for directive in directives {
            let matched: Bool
            if let cached = matchedSections[directive.section] { matched = cached }
            else {
                var all = true
                for patterns in directive.conditions {
                    if try !Self.matches(alias, patterns: patterns, budget: &budget) { all = false; break }
                }
                matched = all
                matchedSections[directive.section] = matched
            }
            guard matched else { continue }
            let key = directive.keyword, arguments = directive.arguments
            if key == "identityfile" {
                hasIdentityFile = true
                if arguments.count != 1 { problems.append(Problem(key, "IdentityFile requires one bounded reference.")) }
                else if let value = arguments.first, value != "none", !identities.contains(value) { identities.append(value) }
                continue
            }
            if key == "certificatefile" {
                if arguments.count != 1 { problems.append(Problem(key, "CertificateFile requires one bounded reference.")) }
                else if let value = arguments.first, !certificates.contains(value) { certificates.append(value) }
                continue
            }
            if key == "proxycommand" || key == "proxyjump" {
                if selectedProxy { continue }
                selectedProxy = true
            }
            guard options[key] == nil else { continue }
            options[key] = arguments
            let value = arguments.first ?? ""
            switch key {
            case "hostname", "port", "user", "hostkeyalias", "preferredauthentications", "pubkeyauthentication", "passwordauthentication", "kbdinteractiveauthentication", "identitiesonly":
                if arguments.count != 1 { problems.append(Problem(key, "This SSH setting requires exactly one value; its semantics remain unresolved.")) }
            case "userknownhostsfile", "globalknownhostsfile", "revokedhostkeys":
                // The whole first matching list is resolved against a frozen
                // file inventory at export, separately for every route and hop.
                break
            case "proxyjump":
                // The complete ordered dependency planner validates this value
                // in its actual destination/transit context before publication.
                break
            case "proxycommand", "identityagent", "pkcs11provider", "securitykeyprovider", "remotecommand":
                if arguments != ["none"] { problems.append(Problem(key, "This route depends on an unsupported proxy, agent, external key provider, or command. No executable value was exported.")) }
            case "canonicalizehostname", "checkhostip", "forwardagent", "forwardx11", "forwardx11trusted", "gssapiauthentication", "hostbasedauthentication", "permitlocalcommand", "batchmode":
                if arguments != ["no"] { problems.append(Problem(key, "This enabled SSH behavior is not represented by the mobile route and must be resolved explicitly.")) }
            case "stricthostkeychecking":
                if arguments.count != 1 || !["yes", "ask"].contains(value) { problems.append(Problem(key, "Automatic or disabled host verification is not a portable trust policy. Review the route's host identity explicitly.")) }
            case "hostkeyalgorithms", "casignaturealgorithms", "pubkeyacceptedalgorithms":
                switch Self.hostAlgorithmSelection(arguments, certificateAuthority: key == "casignaturealgorithms") {
                case .allowlist: break
                case .preferenceOnly:
                    problems.append(Problem(key, "The source's prepended algorithm preference is inactive on the phone. The phone keeps its qualified modern algorithms and does not enable additional or weaker algorithms from this preference.", required: false))
                case .unresolved:
                    problems.append(Problem(key, "This algorithm expression is not a qualified literal allowlist. Default-dependent additions/removals, patterns, unknown names and malformed lists remain unresolved; no source defaults were guessed."))
                }
            case "kexalgorithms", "ciphers", "macs":
                switch Self.transportAlgorithmSelection(arguments, keyword: key) {
                case .allowlist: break
                case .preferenceOnly:
                    problems.append(Problem(key, "The source's prepended algorithm preference is inactive on the phone. The phone keeps its qualified modern algorithms and does not enable additional or weaker algorithms from this preference.", required: false))
                case .unresolved:
                    problems.append(Problem(key, "This transport algorithm expression is not a qualified literal allowlist. Default-dependent additions/removals, patterns, unknown names and malformed lists remain unresolved; no source defaults were guessed."))
                }
            case "sessiontype":
                if arguments != ["default"] { problems.append(Problem(key, "This non-shell session type is not implemented by the mobile route.")) }
            case "loglevel", "hashknownhosts", "addkeystoagent", "usekeychain", "visualhostkey":
                problems.append(Problem(key, "This desktop presentation or local key-storage preference is not carried to the phone.", required: false))
            default:
                problems.append(Problem(key, "This configured SSH setting has no qualified mobile equivalent. It was not silently replaced with backend defaults."))
            }
        }
        if !hasIdentityFile {
            // Documented OpenSSH default order. Merely returning these references
            // does not authorize unrelated agent identities or load a private key.
            identities = ["~/.ssh/id_rsa", "~/.ssh/id_ecdsa", "~/.ssh/id_ecdsa_sk", "~/.ssh/id_ed25519", "~/.ssh/id_ed25519_sk", "~/.ssh/id_mldsa44_ed25519"]
            problems.append(Problem("default_identities", "No IdentityFile was configured. Standard OpenSSH public-key file candidates were suggested in documented order; only supplied, validated public identities are represented. Agent and implicit certificate inventories were not collected.", required: false))
        }
        if options["pubkeyauthentication"] == ["no"] { identities = []; certificates = [] }
        if identities.count > 8 {
            identities = []; certificates = []
            problems.append(Problem("identityfile", "The route exceeds the eight-candidate identity limit. No partial prefix was exported; select a smaller explicit identity policy."))
        }
        if certificates.count > 8 {
            identities = []; certificates = []
            problems.append(Problem("certificatefile", "The route exceeds the eight-candidate certificate limit. No partial prefix was exported; select a smaller explicit identity policy."))
        }
        if let values = options["identitiesonly"], ![["yes"], ["no"]].contains(values) {
            problems.append(Problem("identitiesonly", "The identity restriction is invalid or unresolved."))
        }
        return Resolution(options: options, identities: identities, certificates: certificates, problems: problems)
    }

    private enum AlgorithmSelection {
        case allowlist([String]), preferenceOnly, unresolved
    }

    /// Literal OpenSSH signature names, not public-key blob names. The finite
    /// source vocabulary includes known unsupported families so a restrictive
    /// source remains restrictive on import; it never makes those families
    /// usable by the mobile backend. An unknown name invalidates the whole
    /// source list, as OpenSSH does, rather than silently admitting its suffix.
    ///
    /// OpenSSH kex_assemble_names expands +, - and ^ using runtime defaults.
    /// This passive snapshot cannot reconstruct those defaults. Add/remove
    /// expressions remain blocked. A qualified ^ list stays explicitly inert
    /// (as in the desktop exporter); it creates no guessed effective allowlist
    /// and cannot add a weaker algorithm to the phone's baseline.
    private static func hostAlgorithmSelection(_ arguments: [String], certificateAuthority: Bool) -> AlgorithmSelection {
        let raw: Set<String> = ["ssh-ed25519", "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521",
            "sk-ssh-ed25519@openssh.com", "sk-ecdsa-sha2-nistp256@openssh.com",
            "webauthn-sk-ecdsa-sha2-nistp256@openssh.com", "rsa-sha2-512", "rsa-sha2-256",
            "ssh-rsa", "ssh-dss", "ssh-mldsa44-ed25519"]
        let certificates: Set<String> = ["ssh-ed25519-cert-v01@openssh.com", "ecdsa-sha2-nistp256-cert-v01@openssh.com",
            "ecdsa-sha2-nistp384-cert-v01@openssh.com", "ecdsa-sha2-nistp521-cert-v01@openssh.com",
            "sk-ssh-ed25519-cert-v01@openssh.com", "sk-ecdsa-sha2-nistp256-cert-v01@openssh.com",
            "webauthn-sk-ecdsa-sha2-nistp256-cert-v01@openssh.com", "rsa-sha2-512-cert-v01@openssh.com",
            "rsa-sha2-256-cert-v01@openssh.com", "ssh-rsa-cert-v01@openssh.com", "ssh-dss-cert-v01@openssh.com",
            "ssh-mldsa44-ed25519-cert"]
        let allowed = certificateAuthority ? raw : raw.union(certificates)
        return literalAlgorithmSelection(arguments, allowed: allowed)
    }

    /// OpenSSH's public transport names at revision 1fbdcb402516aacce59b4cc7b7d98f06820a1e44
    /// (kex.h/kex-names.c, cipher.c and mac.c). This describes source syntax,
    /// not the phone's qualified transport profile. Retaining a known but
    /// unavailable name cannot widen the separately enforced native policy.
    private static let transportAlgorithmNames: [String: Set<String>] = [
        "kexalgorithms": ["diffie-hellman-group1-sha1", "diffie-hellman-group14-sha1",
            "diffie-hellman-group14-sha256", "diffie-hellman-group16-sha512", "diffie-hellman-group18-sha512",
            "diffie-hellman-group-exchange-sha1", "diffie-hellman-group-exchange-sha256",
            "ecdh-sha2-nistp256", "ecdh-sha2-nistp384", "ecdh-sha2-nistp521",
            "curve25519-sha256", "curve25519-sha256@libssh.org", "sntrup761x25519-sha512",
            "sntrup761x25519-sha512@openssh.com", "mlkem768x25519-sha256", "mlkem768nistp256-sha256"],
        "ciphers": ["3des-cbc", "aes128-cbc", "aes192-cbc", "aes256-cbc", "aes128-ctr", "aes192-ctr",
            "aes256-ctr", "aes128-gcm@openssh.com", "aes256-gcm@openssh.com", "chacha20-poly1305@openssh.com"],
        "macs": ["hmac-sha1", "hmac-sha1-96", "hmac-sha2-256", "hmac-sha2-512", "hmac-md5", "hmac-md5-96",
            "umac-64@openssh.com", "umac-128@openssh.com", "hmac-sha1-etm@openssh.com", "hmac-sha1-96-etm@openssh.com",
            "hmac-sha2-256-etm@openssh.com", "hmac-sha2-512-etm@openssh.com", "hmac-md5-etm@openssh.com",
            "hmac-md5-96-etm@openssh.com", "umac-64-etm@openssh.com", "umac-128-etm@openssh.com"]
    ]

    private static func transportAlgorithmSelection(_ arguments: [String], keyword: String) -> AlgorithmSelection {
        guard let allowed = transportAlgorithmNames[keyword] else { return .unresolved }
        return literalAlgorithmSelection(arguments, allowed: allowed)
    }

    private static func literalAlgorithmSelection(_ arguments: [String], allowed: Set<String>) -> AlgorithmSelection {
        guard arguments.count == 1, let expression = arguments.first, !expression.isEmpty,
              expression.utf8.count <= 64 * 129 else { return .unresolved }
        let preference = expression.first == "^"
        let text = preference ? String(expression.dropFirst()) : expression
        let names = text.split(separator: ",", omittingEmptySubsequences: false).map(String.init)
        guard (1...64).contains(names.count) else { return .unresolved }
        guard names.allSatisfy({ allowed.contains($0) }) else { return .unresolved }
        if preference { return .preferenceOnly }
        var seen = Set<String>()
        return .allowlist(names.filter { seen.insert($0).inserted })
    }

    private static func authentication(_ options: [String: [String]], problems: inout [Problem]) -> [String] {
        let switches = ["publickey": "pubkeyauthentication", "password": "passwordauthentication", "keyboard-interactive": "kbdinteractiveauthentication"]
        var enabled = Set<String>()
        for (method, key) in switches {
            let value = options[key] ?? ["yes"]
            if value == ["yes"] { enabled.insert(method) }
            else if value != ["no"] { problems.append(Problem(key, "The authentication policy is invalid or unsupported; no backend default was substituted.")) }
        }
        let preferred = (options["preferredauthentications"]?.first ?? "publickey,keyboard-interactive,password").split(separator: ",", omittingEmptySubsequences: false).map(String.init)
        var result: [String] = []
        for method in preferred {
            if switches[method] != nil {
                if enabled.contains(method), !result.contains(method) { result.append(method) }
            } else if method == "gssapi-with-mic", options["gssapiauthentication"] == nil || options["gssapiauthentication"] == ["no"] {
                continue
            } else if method == "hostbased", options["hostbasedauthentication"] == nil || options["hostbasedauthentication"] == ["no"] {
                continue
            } else { problems.append(Problem("preferredauthentications", "The ordered authentication policy contains an unsupported method.")) }
        }
        if result.isEmpty {
            // Structurally represent the machine without granting a usable policy.
            problems.append(Problem("authentication", "No permitted supported authentication method remains. This route is inactive until its policy is deliberately replaced."))
            result = ["publickey"]
        }
        return result
    }

    private static func localReference(_ reference: String) -> Bool {
        (reference.hasPrefix("/") || reference.hasPrefix("~/")) && !reference.contains("%") && !reference.contains("$") &&
        !reference.contains("\\") && !reference.unicodeScalars.contains(where: { $0.value < 32 || $0.value == 127 })
    }
    private static func knownHostsReference(_ reference: String) -> Bool {
        !reference.isEmpty && reference.utf8.count <= FTLimit.text && localReference(reference)
            && !reference.split(separator: "/").contains("..")
    }
    private static func knownHostsReferences(_ options: [String: [String]], problems: inout [Problem]) -> [String] {
        let defaults = [("userknownhostsfile", ["~/.ssh/known_hosts", "~/.ssh/known_hosts2"]),
                        ("globalknownhostsfile", ["/etc/ssh/ssh_known_hosts", "/etc/ssh/ssh_known_hosts2"])]
        var result: [String] = [], seen = Set<String>()
        for (keyword, fallback) in defaults {
            let references = options[keyword] ?? fallback
            if references.count == 1, references[0].lowercased() == "none" { continue }
            guard !references.isEmpty, references.count <= maximumKnownHostsFilesPerSetting,
                  !references.contains(where: { $0.lowercased() == "none" }),
                  references.allSatisfy(knownHostsReference) else {
                problems.append(Problem(keyword, "The complete known-hosts file list needs unsupported relative-path, token, environment, named-user or parent-directory resolution, mixes none with paths, or exceeds the sixteen-file limit. No partial list was substituted."))
                continue
            }
            for reference in references where seen.insert(reference).inserted { result.append(reference) }
        }
        return result
    }
    private static func hostRevocationReferences(_ options: [String: [String]], problems: inout [Problem]) -> [String] {
        guard let references = options["revokedhostkeys"] else { return [] }
        if references.count == 1, references[0].lowercased() == "none" { return [] }
        guard !references.isEmpty, references.count <= maximumKnownHostsFilesPerSetting,
              !references.contains(where: { $0.lowercased() == "none" }),
              references.allSatisfy({ knownHostsReference($0) && !$0.contains(where: { "*?[]".contains($0) }) }) else {
            problems.append(Problem("revokedhostkeys", "The complete revocation-file list needs unsupported relative-path, token, environment, glob, named-user or parent-directory resolution, mixes none with paths, or exceeds the sixteen-file limit. No partial policy was substituted."))
            return []
        }
        var seen = Set<String>()
        return references.filter { seen.insert($0).inserted }
    }
    private static func validUser(_ user: String) -> Bool {
        !user.isEmpty && user.utf8.count <= 256 && !user.unicodeScalars.contains(where: { $0.value <= 32 || $0.value == 127 })
    }
    private static func merged(_ problems: [Problem]) -> [Problem] {
        var order: [String] = [], map: [String: Problem] = [:]
        for problem in problems {
            if let old = map[problem.setting] {
                if problem.required && !old.required { map[problem.setting] = problem }
            } else { order.append(problem.setting); map[problem.setting] = problem }
        }
        return order.compactMap { map[$0] }
    }

    private static func lines(_ data: Data, site: String) throws -> [Substring] {
        guard data.count <= maximumSourceBytes, let text = String(data: data, encoding: .utf8), !text.contains("\0") else {
            throw FTError.limit(site + ".bytes_or_encoding")
        }
        let lines = text.split(separator: "\n", omittingEmptySubsequences: false)
        guard lines.count <= maximumLines else { throw FTError.limit(site + ".lines") }
        return lines
    }
    private static func directive(_ line: Substring) throws -> (String, [String])? {
        guard line.utf8.count <= FTLimit.text else { throw FTError.limit("ssh.config_line") }
        let text = line.trimmingCharacters(in: .whitespacesAndNewlines)
        if text.isEmpty || text.hasPrefix("#") { return nil }
        let bytes = Array(text.utf8)
        var i = 0
        while i < bytes.count, bytes[i] != 32, bytes[i] != 9, bytes[i] != 61 { i += 1 }
        let keywordBytes = bytes[..<i]
        guard !keywordBytes.isEmpty, keywordBytes.allSatisfy({ (65...90).contains($0) || (97...122).contains($0) || (48...57).contains($0) }) else {
            throw FTError.malformed("ssh.keyword")
        }
        var keyword = String(decoding: keywordBytes, as: UTF8.self).lowercased()
        if keyword == "challengeresponseauthentication" { keyword = "kbdinteractiveauthentication" }
        // OpenSSH aliases share one first-obtained option. Keeping two slots
        // would let a later spelling override a restrictive earlier policy.
        if keyword == "pubkeyacceptedkeytypes" { keyword = "pubkeyacceptedalgorithms" }
        while i < bytes.count, bytes[i] == 32 || bytes[i] == 9 { i += 1 }
        if i < bytes.count, bytes[i] == 61 { i += 1 }
        var result: [String] = [], token: [UInt8] = [], quoted = false, active = false
        while i < bytes.count {
            let byte = bytes[i]; i += 1
            if byte == 34 { quoted.toggle(); active = true; continue }
            if byte == 35 && !quoted { break }
            if !quoted && (byte == 32 || byte == 9) {
                if active { result.append(String(decoding: token, as: UTF8.self)); token = []; active = false }
                continue
            }
            guard byte >= 32 || byte == 9 else { throw FTError.malformed("ssh.control") }
            if byte == 92 && quoted && i < bytes.count && [34, 92].contains(bytes[i]) {
                token.append(bytes[i]); i += 1
            } else { token.append(byte) }
            active = true
        }
        guard !quoted else { throw FTError.malformed("ssh.quote") }
        if active { result.append(String(decoding: token, as: UTF8.self)) }
        guard !result.isEmpty, result.count <= 256 else { throw FTError.malformed("ssh.arguments") }
        return (keyword, result)
    }

    /// Glob matching uses bounded iterative backtracking, not an attacker-built
    /// regular expression or recursion. Both input and pattern have source caps.
    private static func matches(_ value: String, patterns: [String], ignoreCase: Bool = false, budget: inout MatchBudget) throws -> Bool {
        let value = ignoreCase ? asciiLowercase(value) : value
        var positive = false
        for item in patterns {
            try budget.consume()
            let negated = item.hasPrefix("!")
            let raw = negated ? String(item.dropFirst()) : item
            let pattern = ignoreCase ? asciiLowercase(raw) : raw
            if try glob(value, pattern, budget: &budget) {
                if negated { return false }
                positive = true
            }
        }
        return positive
    }
    private static func glob(_ value: String, _ pattern: String, budget: inout MatchBudget) throws -> Bool {
        let text = Array(value.utf8), pattern = Array(pattern.utf8)
        var t = 0, p = 0, star: Int?, retry = 0
        while t < text.count {
            try budget.consume()
            if p < pattern.count && (pattern[p] == 63 || pattern[p] == text[t]) { t += 1; p += 1 }
            else if p < pattern.count && pattern[p] == 42 { star = p; p += 1; retry = t }
            else if let previous = star { retry += 1; t = retry; p = previous + 1 }
            else { return false }
        }
        while p < pattern.count && pattern[p] == 42 { try budget.consume(); p += 1 }
        return p == pattern.count
    }

    private static func userCertificate(_ data: Data) throws -> SSHUserCertificate {
        guard !data.isEmpty, data.count <= FTLimit.key else { throw FTError.limit("ssh.certificate_file") }
        if data.first == 0 { return try SSHUserCertificate(blob: data) }
        guard let text = String(data: data, encoding: .utf8) else { throw FTError.malformed("ssh.certificate_text") }
        let lines = text.split(whereSeparator: { $0 == "\n" || $0 == "\r" }).filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
        guard lines.count == 1 else { throw FTError.malformed("ssh.certificate_lines") }
        let fields = lines[0].split(whereSeparator: { $0 == " " || $0 == "\t" })
        guard fields.count >= 2, let blob = Data(base64Encoded: String(fields[1])),
              blob.count <= SSHUserCertificate.maximumBlobBytes, blob.base64EncodedString() == fields[1] else {
            throw FTError.malformed("ssh.certificate_base64")
        }
        let certificate = try SSHUserCertificate(blob: blob)
        guard certificate.algorithm == fields[0] else { throw FTError.malformed("ssh.certificate_type") }
        return certificate
    }

    private static func publicKey(_ data: Data) throws -> PublicKey {
        guard !data.isEmpty, data.count <= FTLimit.key else { throw FTError.limit("ssh.public_key") }
        let algorithm: String, blob: Data
        if data.first == 0 {
            var reader = ByteCursor(data)
            guard let name = String(data: try reader.sshString(cap: 128), encoding: .utf8) else { throw FTError.malformed("ssh.public_key_type") }
            algorithm = name; blob = data
        } else {
            guard let text = String(data: data, encoding: .utf8) else { throw FTError.malformed("ssh.public_key_text") }
            let lines = text.split(whereSeparator: { $0 == "\n" || $0 == "\r" }).filter { !$0.trimmingCharacters(in: .whitespaces).isEmpty }
            guard lines.count == 1 else { throw FTError.malformed("ssh.public_key_lines") }
            let fields = lines[0].split(whereSeparator: { $0 == " " || $0 == "\t" })
            guard fields.count >= 2, let decoded = Data(base64Encoded: String(fields[1])), decoded.count <= FTLimit.key,
                  decoded.base64EncodedString() == fields[1] else { throw FTError.malformed("ssh.public_key_base64") }
            algorithm = String(fields[0]); blob = decoded
        }
        var reader = ByteCursor(blob)
        guard try reader.sshString(cap: 128) == Data(algorithm.utf8) else { throw FTError.malformed("ssh.public_key_type") }
        switch algorithm {
        case "ssh-ed25519":
            guard try reader.sshString(cap: 32).count == 32 else { throw FTError.malformed("ssh.ed25519_public") }
        case "ssh-rsa":
            let exponent = try reader.sshString(cap: 16), modulus = try reader.sshString(cap: 2049)
            guard positiveMPInt(exponent), positiveMPInt(modulus), modulus.count >= 129 else { throw FTError.malformed("ssh.rsa_public") }
        case "ecdsa-sha2-nistp256", "ecdsa-sha2-nistp384", "ecdsa-sha2-nistp521":
            let curve = String(algorithm.dropFirst("ecdsa-sha2-".count))
            let pointLength = curve == "nistp256" ? 65 : (curve == "nistp384" ? 97 : 133)
            guard try reader.sshString(cap: 16) == Data(curve.utf8) else { throw FTError.malformed("ssh.ecdsa_curve") }
            let point = try reader.sshString(cap: pointLength)
            guard point.count == pointLength, point.first == 4 else { throw FTError.malformed("ssh.ecdsa_point") }
        default: throw FTError.unsupported("ssh.public_key_family")
        }
        guard reader.remaining == 0 else { throw FTError.malformed("ssh.public_key_trailing") }
        return PublicKey(algorithm: algorithm, blob: blob)
    }
    private static func positiveMPInt(_ data: Data) -> Bool {
        guard let first = data.first, first < 128 else { return false }
        if first == 0 { return data.count > 1 && data[data.startIndex + 1] >= 128 }
        return true
    }
    /// OpenSSH canonicalizes numeric addresses even without CanonicalizeHostname,
    /// using the platform's numeric representation. Keep this separate from the
    /// workspace endpoint: IPv4-mapped IPv6 has an IPv6 lookup name in OpenSSH,
    /// while the mobile trust scope intentionally merges it with the IPv4 host.
    /// inet_pton/inet_ntop perform no DNS lookup or network access.
    private static func sourceLookupHost(_ value: String) throws -> String {
        #if canImport(Darwin) || canImport(Glibc)
        var address = in6_addr()
        if value.withCString({ inet_pton(AF_INET6, $0, &address) }) == 1 {
            var output = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
            let converted = withUnsafePointer(to: &address) { address in
                output.withUnsafeMutableBufferPointer { buffer in
                    inet_ntop(AF_INET6, UnsafeRawPointer(address), buffer.baseAddress, socklen_t(buffer.count)) != nil
                }
            }
            guard converted else { throw FTError.malformed("ssh.numeric_lookup") }
            return String(decoding: output.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self)
        }
        #endif
        // DNS names and explicit HostKeyAlias values keep their source spelling
        // after OpenSSH's lowercase conversion, including any trailing dot.
        return asciiLowercase(value)
    }
    /// OpenSSH's lowercase() folds unsigned bytes, not Unicode characters.
    /// Preserve every non-ASCII UTF-8 byte in lookup names and signed
    /// principals; Unicode folding or IDNA belongs only to denial scopes.
    private static func asciiLowercase(_ value: String) -> String {
        String(decoding: value.utf8.map { (65...90).contains($0) ? $0 + 32 : $0 }, as: UTF8.self)
    }
    private static func knownHostMatches<C: AirGapCryptography>(_ lookup: String, names: KnownHost.Names,
                                                               budget: inout MatchBudget, using crypto: C) throws -> Bool {
        switch names {
        case .patterns(let patterns):
            return try matches(lookup, patterns: patterns, ignoreCase: true, budget: &budget)
        case .hashed(let salt, let digest):
            try budget.consumeHash()
            let candidate = try crypto.hmacSHA1(key: salt, message: Data(lookup.utf8))
            guard candidate.count == 20 else { throw FTError.malformed("ssh.known_hosts_hash_result") }
            return candidate == digest
        }
    }
    private static func hashedHost(_ field: String) -> KnownHost.Names? {
        // OpenSSH v1 permits exactly one hashed hostname, without a wildcard,
        // negation, comma list, unknown hash version, or noncanonical base64.
        let parts = field.split(separator: "|", omittingEmptySubsequences: false)
        guard parts.count == 4, parts[0].isEmpty, parts[1] == "1",
              let salt = Data(base64Encoded: String(parts[2])), salt.count == 20,
              let digest = Data(base64Encoded: String(parts[3])), digest.count == 20,
              salt.base64EncodedString() == parts[2], digest.base64EncodedString() == parts[3]
        else { return nil }
        return .hashed(salt: salt, digest: digest)
    }
    private static func knownHosts(_ data: Data?) throws -> (entries: [KnownHost], problems: [Problem]) {
        guard let data else { return ([], []) }
        let lines = try lines(data, site: "ssh.known_hosts")
        var entries: [KnownHost] = [], problems: [Problem] = []
        for line in lines {
            guard line.utf8.count <= 16384 else { throw FTError.limit("ssh.known_hosts_line") }
            let text = line.trimmingCharacters(in: .whitespacesAndNewlines)
            if text.isEmpty || text.hasPrefix("#") { continue }
            var fields = text.split(whereSeparator: { $0 == " " || $0 == "\t" })
            var marker = ""
            if fields.first?.hasPrefix("@") == true { marker = String(fields.removeFirst()) }
            guard fields.count >= 3, fields.first?.hasPrefix("@") != true else {
                problems.append(Problem("known_hosts", "A known-hosts record is malformed; applicable trust or revocation constraints cannot be determined.")); continue
            }
            let patterns = String(fields[0]).split(separator: ",", omittingEmptySubsequences: false).map(String.init)
            guard patterns.count <= 128, patterns.allSatisfy({ !$0.isEmpty && $0.utf8.count <= FTLimit.text }) else {
                throw FTError.limit("ssh.known_hosts_patterns")
            }
            let names: KnownHost.Names
            if patterns.contains(where: { $0.contains("|") }) {
                guard patterns.count == 1, let hashed = hashedHost(patterns[0]) else {
                    problems.append(Problem("hashed_known_hosts", "A hashed known-hosts record is malformed or uses an unsupported format. Its applicable trust or revocation constraints cannot be determined.")); continue
                }
                names = hashed
            } else {
                names = .patterns(patterns)
            }
            let keyData = Data((String(fields[1]) + " " + String(fields[2])).utf8)
            entries.append(KnownHost(names: names, marker: marker, key: try? publicKey(keyData)))
        }
        return (entries, merged(problems))
    }
    private static func theme(id: String) -> JSONValue {
        .object(["id": .string(id), "name": .string("FrankenTerm Cobalt"), "foreground": .string("#EAF2FF"),
            "background": .string("#10223C"), "accent": .string("#3B82F6"), "cursor_foreground": .string("#10223C"),
            "cursor_background": .string("#FFFFFF"), "cursor_border": .string("#FFFFFF"),
            "selection_foreground": .string("#FFFFFF"), "selection_background": .string("#345D91"),
            "ansi": .array(["#14253D", "#FF6B7A", "#7BD88F", "#FFD166", "#6DA9FF", "#C792EA", "#66D9E8", "#CEDAF0",
                "#657B99", "#FF9AA5", "#A4E8B2", "#FFE29A", "#9BC3FF", "#DDB4F5", "#98E8F1", "#FFFFFF"].map(JSONValue.string))])
    }
}
