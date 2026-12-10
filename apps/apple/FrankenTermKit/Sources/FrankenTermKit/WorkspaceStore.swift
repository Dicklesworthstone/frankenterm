import Foundation
#if canImport(Darwin)
import Darwin
#elseif canImport(Glibc)
import Glibc
#endif

public enum WorkspaceStorageSlot: String, Sendable { case catalog, journal }

/// A successful write is atomic and durable. A thrown write may have published;
/// callers MUST reconcile by reading, not delete the candidate's credentials.
/// Exclusive access covers the whole journal/vault/catalog transaction.
public protocol WorkspacePersistence: Sendable {
    func withExclusiveAccess<T>(_ body: () throws -> T) throws -> T
    func read(_ slot: WorkspaceStorageSlot, limit: Int) throws -> Data?
    func write(_ data: Data, to slot: WorkspaceStorageSlot) throws
    func removeJournal() throws
}

/// Implementations are synchronous, used only on the store actor, never MainActor.
/// create must not replace an existing item or relax its access policy.
public protocol WorkspaceCredentialVault: Sendable {
    func create(account: String, privateContainer: Data, fingerprint: String) throws
    func fingerprint(account: String) throws -> String?
    /// Read bounded public attributes of this exact protected item. Never read
    /// private material, prompt, enumerate accounts or infer identity from a label.
    func publicIdentity(account: String) throws -> SSHPublicIdentity?
    /// Explicitly reviewed reimport may fill missing public metadata on a
    /// fingerprint-matching item. Preserve its account, private value and ACL.
    /// False means this operation is unsupported and changed nothing.
    func enrichPublicIdentity(account: String, identity: SSHPublicIdentity) throws -> Bool
    func remove(account: String) throws
}

public extension WorkspaceCredentialVault {
    func publicIdentity(account: String) throws -> SSHPublicIdentity? { nil }
    func enrichPublicIdentity(account: String, identity: SSHPublicIdentity) throws -> Bool { false }
}

public enum WorkspaceStoreError: Error, Equatable, Sendable, LocalizedError {
    case reviewRequired, staleReview, removalNeedsApproval, revokedIdentity
    case sourceReplacementNeedsApproval, securityChangesNeedApproval
    case conflictingExport, rollbackNeedsApproval, importHistoryFull
    case corruptStore, busy, recoveryRequired
    public static var immutableExportConflict: Self { .conflictingExport }
    public var errorDescription: String? {
        switch self {
        case .reviewRequired: return "Confirm the source, comparison value, and import contents first."
        case .staleReview: return "The saved workspace changed. Review the import again."
        case .removalNeedsApproval: return "This import removes machines. Explicit replacement approval is required."
        case .sourceReplacementNeedsApproval: return "This source claims an existing workspace. Explicitly associate this reviewed export with that saved workspace before replacing it."
        case .securityChangesNeedApproval: return "Review and explicitly approve the connection, credential, or host-trust changes before replacing this workspace."
        case .revokedIdentity: return "This import includes a locally revoked identity."
        case .conflictingExport: return "This export reuses a previously accepted bundle or transfer ID with different contents. Create a new export on the source."
        case .rollbackNeedsApproval: return "This is an earlier accepted export. Review and approve restoring its older settings."
        case .importHistoryFull: return "The protected import history is full. New exports cannot be accepted without forgetting replay protection. Existing accepted recordings remain available."
        case .corruptStore: return "Workspace storage could not be validated. No credentials were removed."
        case .busy: return "Another workspace transaction is active."
        case .recoveryRequired: return "The import outcome needs storage recovery. Do not assume it was rolled back."
        }
    }
}

public struct InstalledWorkspace: Codable, Sendable, Identifiable {
    public struct Binding: Codable, Equatable, Sendable {
        public let credentialID: String, fingerprint: String, account: String
    }
    public struct InactiveSetting: Codable, Sendable {
        public let entityID: String, setting: String, original: Data
    }
    public struct PortabilityFinding: Codable, Sendable {
        public let entityID: String, setting: String, disposition: UInt64, reason: String
    }
    public let id: UUID
    public let revision: UUID
    public let manifest: Data
    public let envelopeDigest: Data
    public let bindings: [Binding]
    public let inactiveSettings: [InactiveSetting]
    public let findings: [PortabilityFinding]
    /// Phone-generated public identities and reviewed local route choices are
    /// separate from the authenticated imported manifest and its digest.
    public let deviceKeys: [WorkspaceDeviceKey]
    public let deviceKeyAssignments: [WorkspaceDeviceKeyAssignment]
    public let hostKeyPins: [WorkspaceHostKeyPin]
    public let certificateRenewals: [WorkspaceCertificateRenewal]
    /// Restoring never executes imported auto-connect preferences, even on
    /// relaunch. Only a deliberate Connect action for this exact saved revision
    /// clears the gate; a new import or offline restore arms it again.
    public fileprivate(set) var connectLater: Bool
    public func document() throws -> WorkspaceDocument {
        let imported = try importedDocument()
        let effective = try WorkspaceDeviceKeyOverlay.document(imported: imported, keys: deviceKeys,
                                                                assignments: deviceKeyAssignments)
        let trusted = try WorkspaceHostKeyOverlay.document(effective: effective, imported: imported, pins: hostKeyPins)
        return try WorkspaceCertificateRenewalOverlay.document(effective: trusted, imported: imported,
                                                               renewals: certificateRenewals)
    }

    init(id: UUID, revision: UUID, manifest: Data, envelopeDigest: Data, bindings: [Binding],
         inactiveSettings: [InactiveSetting], findings: [PortabilityFinding], connectLater: Bool,
         deviceKeys: [WorkspaceDeviceKey] = [], deviceKeyAssignments: [WorkspaceDeviceKeyAssignment] = [],
         hostKeyPins: [WorkspaceHostKeyPin] = [], certificateRenewals: [WorkspaceCertificateRenewal] = []) {
        self.id = id; self.revision = revision; self.manifest = manifest; self.envelopeDigest = envelopeDigest
        self.bindings = bindings; self.inactiveSettings = inactiveSettings; self.findings = findings
        self.connectLater = connectLater; self.deviceKeys = deviceKeys; self.deviceKeyAssignments = deviceKeyAssignments
        self.hostKeyPins = hostKeyPins
        self.certificateRenewals = certificateRenewals
    }

    private enum CodingKeys: String, CodingKey {
        case id, revision, manifest, envelopeDigest, bindings, inactiveSettings, findings, connectLater
        case deviceKeys, deviceKeyAssignments, hostKeyPins, certificateRenewals
    }

    public init(from decoder: Decoder) throws {
        let fields = try decoder.container(keyedBy: CodingKeys.self)
        id = try fields.decode(UUID.self, forKey: .id)
        revision = try fields.decode(UUID.self, forKey: .revision)
        manifest = try fields.decode(Data.self, forKey: .manifest)
        envelopeDigest = try fields.decode(Data.self, forKey: .envelopeDigest)
        bindings = try fields.decode([Binding].self, forKey: .bindings)
        inactiveSettings = try fields.decode([InactiveSetting].self, forKey: .inactiveSettings)
        findings = try fields.decode([PortabilityFinding].self, forKey: .findings)
        connectLater = try fields.decode(Bool.self, forKey: .connectLater)
        deviceKeys = try fields.decodeIfPresent([WorkspaceDeviceKey].self, forKey: .deviceKeys) ?? []
        deviceKeyAssignments = try fields.decodeIfPresent([WorkspaceDeviceKeyAssignment].self, forKey: .deviceKeyAssignments) ?? []
        hostKeyPins = try fields.decodeIfPresent([WorkspaceHostKeyPin].self, forKey: .hostKeyPins) ?? []
        certificateRenewals = try fields.decodeIfPresent([WorkspaceCertificateRenewal].self, forKey: .certificateRenewals) ?? []
    }
}

public struct WorkspaceImportReceipt: Sendable {
    public let workspace: InstalledWorkspace
    public let missingCredentialIDs: [String]
    public let cleanupPending: Bool
}

/// A local review of one already accepted public identity. This is neither an
/// archive import nor permission to connect. Only the issuing store can consume
/// it, and the exact saved revision and current revocation policy are rechecked.
public struct WorkspaceCredentialImportReview: Identifiable, Sendable {
    public let id: UUID
    public let workspaceID: UUID
    public let expectedRevision: UUID
    public let workspaceName: String
    /// Pass this exact reference to OpenSSHSourceKeyUnlocker when selecting a
    /// deliberate local file. Unlocking does not itself approve installation.
    public let credential: WorkspaceDocument.Credential
    /// Aliases of the same algorithm and fingerprint in this workspace. All
    /// receive the same protected item; no unrelated identity is repaired.
    public let credentialIDs: [String]
    fileprivate let owner: UUID
}

public struct WorkspaceCredentialImportReceipt: Sendable {
    public let workspace: InstalledWorkspace
    public let credentialIDs: [String]
    public let cleanupPending: Bool
}

public struct WorkspaceReimportReview: Sendable {
    public let expectedRevision: UUID?
    public let removesMachines: Bool
    public let isRollback: Bool
    public let preservedHostRevocationCount: Int
    public let preservedHostRevocationSourceCount: Int
    public let preservedHostRequirementCount: Int
    public let firstAcceptedRevision: UUID?
    public let changeReview: WorkspaceChangeReview?
    public let requiresSourceAssociation: Bool
}

public struct WorkspaceImportAssessment: Sendable {
    public let existingWorkspace: InstalledWorkspace?
    public let firstAcceptedRevision: UUID?
    public let requiresRollbackApproval: Bool
    public let removesMachines: Bool
    public let preservedHostRevocationCount: Int
    public let preservedHostRevocationSourcesByTrustScope: [String: [WorkspaceHostRevocationSource]]
    public var preservedHostRevocationSourceCount: Int {
        Set(preservedHostRevocationSourcesByTrustScope.values.flatMap { $0 }.map {
            $0.sourceKind + ":" + $0.sourceSHA256
        }).count
    }
    public let preservedHostRequirementCount: Int
    public let changeReview: WorkspaceChangeReview?
    /// Encryption and copied namespace IDs do not authenticate a new source.
    /// A previously accepted immutable export already has a local association;
    /// restoring that older export still needs the independent rollback review.
    public let requiresSourceAssociation: Bool
}

/// Phone-local choices are separate from the imported manifest and its trust
/// revision. A new export cannot silently replace an explicit local choice.
/// Missing entries follow the imported default; they never approve networking.
public struct WorkspaceConnectionPreferences: Equatable, Sendable {
    public let autoConnectOverrides: [String: Bool]

    public func automaticallyConnect(_ machine: WorkspaceDocument.Machine) -> Bool {
        autoConnectOverrides[machine.id] ?? machine.autoConnect
    }
}

/// Phone-local navigation order never changes imported group membership,
/// connection intent, or remote mux topology. Stable IDs retain the user's
/// ordering across renamed machines and successive reviewed exports.
public struct WorkspaceNavigationPreferences: Equatable, Sendable {
    public let machineOrderOverrides: [String: [String]]

    public init(machineOrderOverrides: [String: [String]] = [:]) {
        self.machineOrderOverrides = machineOrderOverrides
    }

    public func machineOrder(for group: WorkspaceDocument.Group) -> [String] {
        let members = Set(group.machineOrder)
        var seen = Set<String>()
        return ((machineOrderOverrides[group.id] ?? []) + group.machineOrder).filter {
            members.contains($0) && seen.insert($0).inserted
        }
    }
}

/// One revision-consistent snapshot of actual protected-key availability and
/// mandatory local trust policy for the native browser and future transports.
public struct WorkspaceLocalState: Sendable {
    public let workspace: InstalledWorkspace
    public let connectionPreferences: WorkspaceConnectionPreferences
    public let navigationPreferences: WorkspaceNavigationPreferences
    public let credentialIDs: Set<String>
    public let revokedHostKeysByTrustScope: [String: Set<WorkspaceDocument.HostKey>]
    /// Refused host keys whose block could not be saved: this run of the app
    /// refuses them, a relaunch would not until a retry saves the block.
    public let unsavedHostKeysByTrustScope: [String: Set<WorkspaceDocument.HostKey>]
    public let requiredHostCapabilitiesByTrustScope: [String: Set<String>]
    public let hostAlgorithmPoliciesByTrustScope: [String: WorkspaceHostAlgorithmPolicy]
    public let hostRevocationSourcesByTrustScope: [String: [WorkspaceHostRevocationSource]]
    public let routes: [WorkspaceDocument.RouteReadiness]
}

/// One app-owned actor shared by every scene. There are no suspension points
/// inside a transaction, and the persistence lease also fences other instances.
public actor WorkspaceStore {
    private struct CredentialIdentity: Hashable {
        let algorithm: String
        let fingerprint: String
        init(_ credential: WorkspaceDocument.Credential) {
            algorithm = credential.algorithm; fingerprint = credential.fingerprint
        }
    }
    private struct AcceptedImport: Codable {
        let exporterID: String
        let workspaceID: String
        let bundleID: String
        var transferID: Data?
        let envelopeDigest: Data
        let firstAcceptedRevision: UUID
    }
    private struct HostRevocation: Codable, Hashable {
        let host: String
        let port: UInt16
        let key: WorkspaceDocument.HostKey
    }
    private struct ScopedHostRevocation: Codable, Hashable {
        let workspaceID: UUID
        let scope: String
        let key: WorkspaceDocument.HostKey
    }
    private struct HostRequirement: Codable, Hashable {
        let workspaceID: UUID
        let scope: String
        let capability: String
    }
    private struct ScopedHostAlgorithmPolicy: Codable {
        let workspaceID: UUID
        let scope: String
        let policy: WorkspaceHostAlgorithmPolicy
    }
    private struct StoredHostRevocationSource: Codable {
        let workspaceID: UUID
        let source: WorkspaceHostRevocationSource
    }
    private struct ScopedHostRevocationSources: Codable {
        let workspaceID: UUID
        let scope: String
        let sourceKeys: [String]
    }
    private struct MachineConnectionPreference: Codable {
        let workspaceID: UUID
        let machineID: String
        let autoConnect: Bool
    }
    private struct GroupNavigationPreference: Codable {
        let workspaceID: UUID
        let groupID: String
        let machineIDs: [String]
    }
    private struct Catalog: Codable {
        var version = 12
        var workspaces: [InstalledWorkspace] = []
        var revokedFingerprints: Set<String> = []
        var acceptedImports: [AcceptedImport] = []
        var hostRevocations: Set<HostRevocation> = []
        var scopedHostRevocations: Set<ScopedHostRevocation> = []
        var hostRequirements: Set<HostRequirement> = []
        var hostAlgorithmPolicies: [ScopedHostAlgorithmPolicy] = []
        var hostRevocationSources: [StoredHostRevocationSource] = []
        var hostRevocationSourceScopes: [ScopedHostRevocationSources] = []
        var machineConnectionPreferences: [MachineConnectionPreference] = []
        var groupNavigationPreferences: [GroupNavigationPreference] = []
        var needsSanitizedPublication = false

        init() {}
        private enum CodingKeys: String, CodingKey {
            case version, workspaces, revokedFingerprints, acceptedImports, hostRevocations, scopedHostRevocations, hostRequirements
            case machineConnectionPreferences, groupNavigationPreferences
            case hostAlgorithmPolicies
            case hostRevocationSources, hostRevocationSourceScopes
        }
        init(from decoder: Decoder) throws {
            let fields = try decoder.container(keyedBy: CodingKeys.self)
            let storedVersion = try fields.decode(Int.self, forKey: .version)
            guard (1...12).contains(storedVersion) else { throw WorkspaceStoreError.corruptStore }
            workspaces = try fields.decode([InstalledWorkspace].self, forKey: .workspaces)
            revokedFingerprints = try fields.decode(Set<String>.self, forKey: .revokedFingerprints)
            guard workspaces.count <= 32, revokedFingerprints.count <= 4096 else { throw WorkspaceStoreError.corruptStore }
            if storedVersion == 1 {
                guard !fields.contains(.acceptedImports), !fields.contains(.hostRevocations),
                      !fields.contains(.scopedHostRevocations), !fields.contains(.hostRequirements) else { throw WorkspaceStoreError.corruptStore }
                // A versioned storage migration, never a permissive document
                // import path. Earlier catalogs used a single public-key candidate.
                workspaces = try workspaces.map(WorkspaceStore.migrateVersionOneWorkspace)
                for workspace in workspaces {
                    let document = try workspace.document()
                    acceptedImports.append(.init(exporterID: document.exporterID, workspaceID: document.id,
                        bundleID: document.bundleID, transferID: nil, envelopeDigest: workspace.envelopeDigest,
                        firstAcceptedRevision: workspace.revision))
                }
            } else {
                // Version two is already published. Preserve every historical
                // identity and its original accepted revision during migration.
                acceptedImports = try fields.decode([AcceptedImport].self, forKey: .acceptedImports)
            }
            guard acceptedImports.count <= WorkspaceStore.importHistoryLimit else { throw WorkspaceStoreError.corruptStore }
            // Version three already published endpoint-wide negative trust.
            // Keep its exact representation and decisions; the new fields add
            // alias-scoped denials and mandatory policy without narrowing it.
            if storedVersion >= 3 {
                hostRevocations = try fields.decode(Set<HostRevocation>.self, forKey: .hostRevocations)
            } else if fields.contains(.hostRevocations) { throw WorkspaceStoreError.corruptStore }
            if storedVersion >= 4 {
                scopedHostRevocations = try fields.decode(Set<ScopedHostRevocation>.self, forKey: .scopedHostRevocations)
                hostRequirements = try fields.decode(Set<HostRequirement>.self, forKey: .hostRequirements)
            } else {
                guard !fields.contains(.scopedHostRevocations), !fields.contains(.hostRequirements) else { throw WorkspaceStoreError.corruptStore }
                for workspace in workspaces {
                    for trust in try workspace.document().hostTrust {
                        for key in trust.revokedKeys {
                            if storedVersion < 3 { hostRevocations.insert(.init(host: trust.host, port: trust.port, key: key)) }
                            scopedHostRevocations.insert(.init(workspaceID: workspace.id, scope: trust.canonicalTrustScope, key: key))
                            guard hostRevocations.count <= WorkspaceStore.hostRevocationLimit,
                                  scopedHostRevocations.count <= WorkspaceStore.scopedHostRevocationLimit else { throw WorkspaceStoreError.corruptStore }
                        }
                        for capability in trust.requiredPolicyRequirements {
                            hostRequirements.insert(.init(workspaceID: workspace.id, scope: trust.canonicalTrustScope, capability: capability))
                            guard hostRequirements.count <= WorkspaceStore.hostRequirementLimit else { throw WorkspaceStoreError.corruptStore }
                        }
                    }
                }
            }
            guard hostRevocations.count <= WorkspaceStore.hostRevocationLimit,
                  scopedHostRevocations.count <= WorkspaceStore.scopedHostRevocationLimit,
                  hostRequirements.count <= WorkspaceStore.hostRequirementLimit else { throw WorkspaceStoreError.corruptStore }
            if storedVersion >= 5 {
                machineConnectionPreferences = try fields.decode([MachineConnectionPreference].self, forKey: .machineConnectionPreferences)
            } else {
                guard !fields.contains(.machineConnectionPreferences) else { throw WorkspaceStoreError.corruptStore }
            }
            guard machineConnectionPreferences.count <= WorkspaceStore.connectionPreferenceLimit else {
                throw WorkspaceStoreError.corruptStore
            }
            if storedVersion >= 6 {
                groupNavigationPreferences = try fields.decode([GroupNavigationPreference].self, forKey: .groupNavigationPreferences)
            } else {
                guard !fields.contains(.groupNavigationPreferences) else { throw WorkspaceStoreError.corruptStore }
            }
            guard groupNavigationPreferences.count <= WorkspaceStore.navigationPreferenceLimit else {
                throw WorkspaceStoreError.corruptStore
            }
            if storedVersion < 7, workspaces.contains(where: { !$0.deviceKeys.isEmpty || !$0.deviceKeyAssignments.isEmpty }) {
                throw WorkspaceStoreError.corruptStore
            }
            if storedVersion < 8, workspaces.contains(where: { !$0.hostKeyPins.isEmpty }) {
                throw WorkspaceStoreError.corruptStore
            }
            if storedVersion < 9, workspaces.contains(where: { !$0.certificateRenewals.isEmpty }) {
                throw WorkspaceStoreError.corruptStore
            }
            if storedVersion >= 10 {
                hostAlgorithmPolicies = try fields.decode([ScopedHostAlgorithmPolicy].self, forKey: .hostAlgorithmPolicies)
            } else {
                guard !fields.contains(.hostAlgorithmPolicies),
                      try !workspaces.contains(where: { try $0.importedDocument().hostTrust.contains(where: { $0.algorithmPolicy.isConstrained }) }) else {
                    throw WorkspaceStoreError.corruptStore
                }
            }
            guard hostAlgorithmPolicies.count <= WorkspaceStore.hostAlgorithmPolicyLimit else { throw WorkspaceStoreError.corruptStore }
            if storedVersion < 12 {
                guard !hostAlgorithmPolicies.contains(where: { $0.policy.transport.isConstrained }),
                      !hostRequirements.contains(where: { $0.capability == WorkspaceDocument.transportAlgorithmPolicyCapability }),
                      try !workspaces.contains(where: {
                          try $0.importedDocument().hostTrust.contains(where: { $0.algorithmPolicy.transport.isConstrained })
                      }) else { throw WorkspaceStoreError.corruptStore }
            }
            if storedVersion >= 11 {
                hostRevocationSources = try fields.decode([StoredHostRevocationSource].self, forKey: .hostRevocationSources)
                hostRevocationSourceScopes = try fields.decode([ScopedHostRevocationSources].self, forKey: .hostRevocationSourceScopes)
            } else {
                guard !fields.contains(.hostRevocationSources), !fields.contains(.hostRevocationSourceScopes),
                      try !workspaces.contains(where: { try !$0.importedDocument().hostRevocationSources.isEmpty }) else {
                    throw WorkspaceStoreError.corruptStore
                }
            }
            guard hostRevocationSources.count <= WorkspaceStore.hostRevocationSourceLimit,
                  hostRevocationSourceScopes.count <= WorkspaceStore.hostRevocationScopeLimit else {
                throw WorkspaceStoreError.corruptStore
            }
            needsSanitizedPublication = storedVersion != 12
            // Older catalogs could retain opaque desktop annotations. Reuse the
            // wire validator so neither migration nor re-export can preserve an
            // untyped private value in this public configuration store.
            for index in workspaces.indices {
                let saved = workspaces[index], document = try saved.importedDocument()
                let portability = saved.findings.map {
                    AirGapArchive.Portability(entityID: $0.entityID, setting: $0.setting, disposition: $0.disposition, reason: $0.reason)
                }
                let annotations = saved.inactiveSettings.map {
                    AirGapArchive.Annotation(entityID: $0.entityID, setting: $0.setting, original: $0.original)
                }
                let metadata = try AirGapArchive.validatedMetadata(workspace: document, portability: portability, annotations: annotations)
                if saved.manifest != document.raw || metadata.portability != portability || metadata.annotations != annotations {
                    needsSanitizedPublication = true
                    workspaces[index] = .init(id: saved.id, revision: saved.revision, manifest: document.raw,
                        envelopeDigest: saved.envelopeDigest, bindings: saved.bindings,
                        inactiveSettings: metadata.annotations.map { .init(entityID: $0.entityID, setting: $0.setting, original: $0.original) },
                        findings: metadata.portability.map { .init(entityID: $0.entityID, setting: $0.setting, disposition: $0.disposition, reason: $0.reason) },
                        connectLater: saved.connectLater, deviceKeys: saved.deviceKeys,
                        deviceKeyAssignments: saved.deviceKeyAssignments, hostKeyPins: saved.hostKeyPins,
                        certificateRenewals: saved.certificateRenewals)
                }
            }
        }
    }
    private struct Journal: Codable {
        var version = 1
        let transaction: UUID
        let targetRevision: UUID
        let newAccounts: [String]
        let retiredAccounts: [String]
    }
    private let persistence: any WorkspacePersistence
    // Reuse only a fully validated value for exactly the bytes read this time.
    // Never cache storage availability, journal recovery, or credential access.
    private var validatedCatalog: (bytes: Data, value: Catalog)?
    private let vault: any WorkspaceCredentialVault
    private let sshAuthorizationOwner = UUID()
    private let credentialImportOwner = UUID()
    private let hostKeyPinOwner = UUID()
    private let enrollmentReportOwner = UUID()
    private let certificateRenewalOwner = UUID()
    private let certificateRenewalNow: @Sendable () -> Date
    private var hostKeyProbes: [UUID: WorkspaceHostKeyProbe] = [:]
    private let hostKeyProbeNow: @Sendable () -> ContinuousClock.Instant
    /// Host-key refusals made in this process. A refusal whose write failed
    /// still holds until the app quits; a retry saves it.
    private var processHostRevocations: Set<HostRevocation> = []
    private var processScopedHostRevocations: Set<ScopedHostRevocation> = []
    private static let catalogLimit = 16 * 1024 * 1024
    private static let journalLimit = 128 * 1024
    static let importHistoryLimit = 4096
    static let hostRevocationLimit = 4096
    private static let scopedHostRevocationLimit = 16384
    private static let hostRequirementLimit = 16384
    private static let hostAlgorithmPolicyLimit = 4096
    private static let hostRevocationSourceLimit = 4096
    private static let hostRevocationScopeLimit = 4096
    private static let connectionPreferenceLimit = 4096
    private static let navigationPreferenceLimit = 32 * 64

    public init(persistence: any WorkspacePersistence, vault: any WorkspaceCredentialVault) {
        self.persistence = persistence; self.vault = vault
        hostKeyProbeNow = { ContinuousClock.now }
        certificateRenewalNow = { Date() }
    }

    init(persistence: any WorkspacePersistence, vault: any WorkspaceCredentialVault,
         hostKeyProbeNow: @escaping @Sendable () -> ContinuousClock.Instant) {
        self.persistence = persistence; self.vault = vault; self.hostKeyProbeNow = hostKeyProbeNow
        certificateRenewalNow = { Date() }
    }

    init(persistence: any WorkspacePersistence, vault: any WorkspaceCredentialVault,
         certificateRenewalNow: @escaping @Sendable () -> Date) {
        self.persistence = persistence; self.vault = vault; self.certificateRenewalNow = certificateRenewalNow
        hostKeyProbeNow = { ContinuousClock.now }
    }

    public func load() throws -> [InstalledWorkspace] {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return catalog.workspaces
        }
    }

    public func loadWithCredentialAvailability() throws -> [(workspace: InstalledWorkspace, credentialIDs: Set<String>)] {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return try catalog.workspaces.map { ($0, try availableCredentials($0, catalog: catalog)) }
        }
    }

    /// Route readiness is judged against `support`, the transports and
    /// algorithms this build actually links; the default reports every route
    /// as unsupported, which is right only for a build with no SSH engine.
    public func loadWithLocalPolicy(support: WorkspaceDocument.RouteSupport = .offlineOnly) throws -> [WorkspaceLocalState] {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return try catalog.workspaces.map { workspace in
                let document = try workspace.document()
                let available = try availableCredentials(workspace, catalog: catalog)
                let refused = hostRevocations(workspace.id, document: document, catalog: catalog)
                let saved = hostRevocations(workspace.id, document: document, catalog: catalog, savedOnly: true)
                return .init(workspace: workspace,
                      connectionPreferences: connectionPreferences(workspace.id, catalog: catalog),
                      navigationPreferences: navigationPreferences(workspace.id, catalog: catalog),
                      credentialIDs: available, revokedHostKeysByTrustScope: refused,
                      unsavedHostKeysByTrustScope: refused.reduce(into: [:]) { unsaved, scope in
                          let keys = scope.value.subtracting(saved[scope.key] ?? [])
                          if !keys.isEmpty { unsaved[scope.key] = keys }
                      },
                      requiredHostCapabilitiesByTrustScope: hostRequirements(workspace.id, catalog: catalog),
                      hostAlgorithmPoliciesByTrustScope: hostAlgorithmPolicies(workspace.id, catalog: catalog),
                      hostRevocationSourcesByTrustScope: try hostRevocationSources(workspace.id, catalog: catalog),
                      routes: try readiness(document: document, workspaceID: workspace.id, available: available,
                          findings: workspace.findings, catalog: catalog, support: support))
            }
        }
    }

    /// A fresh local Connect action permits this reviewed revision to use its
    /// connection preferences. Viewing a group, recalling a terminal bookmark,
    /// changing an auto-connect setting, or importing cannot call this on the
    /// user's behalf. Credential and host-policy checks remain independent.
    @discardableResult
    public func approveConnections(workspaceID: UUID, expectedRevision: UUID,
                                   confirmedByUser: Bool) throws -> InstalledWorkspace {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let index = catalog.workspaces.firstIndex(where: { $0.id == workspaceID }),
                  catalog.workspaces[index].revision == expectedRevision else {
                throw WorkspaceStoreError.staleReview
            }
            // Reaffirm durability on a retry after an ambiguous write failure,
            // even if the new value is already visible on readback.
            catalog.workspaces[index].connectLater = false
            try Task.checkCancellation()
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
            return catalog.workspaces[index]
        }
    }

    /// Called after acquiring process-wide offline exclusion, before reading a
    /// restore source. This includes already installed workspaces: dismissing or
    /// cancelling restore must not restart a terminal closed to enter it. The
    /// native owner joins any pending Connect approval before acquiring that
    /// exclusion, so an old callback cannot clear this durable gate afterward.
    @discardableResult
    public func deferConnectionsForOfflineRestore() throws -> [InstalledWorkspace] {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard !catalog.workspaces.isEmpty else { return [] }
            for index in catalog.workspaces.indices { catalog.workspaces[index].connectLater = true }
            try Task.checkCancellation()
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
            return catalog.workspaces
        }
    }

    /// Changes only the phone's future group warm-up preference. It grants no
    /// credential or terminal authority and does not revoke a live connection.
    /// `nil` deliberately restores the imported default. Keep choices for a
    /// temporarily absent machine, so removing/reintroducing its stable ID in
    /// later exports cannot erase the user's override.
    @discardableResult
    public func setMachineAutoConnect(workspaceID: UUID, expectedRevision: UUID,
                                      machineID: String, enabled: Bool?) throws -> WorkspaceConnectionPreferences {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
                  saved.revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
            guard try saved.document().machines.contains(where: { $0.id == machineID }) else { throw FTError.stale }
            let index = catalog.machineConnectionPreferences.firstIndex {
                $0.workspaceID == workspaceID && $0.machineID == machineID
            }
            if let enabled {
                let value = MachineConnectionPreference(workspaceID: workspaceID, machineID: machineID, autoConnect: enabled)
                if let index {
                    catalog.machineConnectionPreferences[index] = value
                } else {
                    guard catalog.machineConnectionPreferences.count < Self.connectionPreferenceLimit else {
                        throw FTError.limit("store.connection_preferences")
                    }
                    catalog.machineConnectionPreferences.append(value)
                }
            } else if let index {
                catalog.machineConnectionPreferences.remove(at: index)
            }
            try Task.checkCancellation()
            // A prior write may be visible even though synchronization failed.
            // Confirm the requested choice durably on repeat calls as well.
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
            return connectionPreferences(workspaceID, catalog: catalog)
        }
    }

    private func connectionPreferences(_ workspaceID: UUID, catalog: Catalog) -> WorkspaceConnectionPreferences {
        .init(autoConnectOverrides: Dictionary(uniqueKeysWithValues: catalog.machineConnectionPreferences
            .filter { $0.workspaceID == workspaceID }.map { ($0.machineID, $0.autoConnect) }))
    }

    /// Save an exact permutation of the reviewed group's membership. Both the
    /// import revision and the previous local order are fenced so a second
    /// scene cannot silently replace a reorder made while its sheet was open.
    /// `nil` resets this group to the imported order without touching sessions.
    @discardableResult
    public func setMachineOrder(workspaceID: UUID, expectedRevision: UUID, groupID: String,
                                expectedOrder: [String], machineIDs: [String]?) throws -> WorkspaceNavigationPreferences {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
                  saved.revision == expectedRevision,
                  let group = try saved.document().groups.first(where: { $0.id == groupID }) else {
                throw WorkspaceStoreError.staleReview
            }
            let preferences = navigationPreferences(workspaceID, catalog: catalog)
            guard preferences.machineOrder(for: group) == expectedOrder else { throw WorkspaceStoreError.staleReview }
            if let machineIDs {
                guard machineIDs.count == group.machineOrder.count,
                      Set(machineIDs).count == machineIDs.count,
                      Set(machineIDs) == Set(group.machineOrder) else { throw FTError.malformed("store.machine_order") }
            }
            let index = catalog.groupNavigationPreferences.firstIndex {
                $0.workspaceID == workspaceID && $0.groupID == groupID
            }
            if let machineIDs {
                if let index {
                    catalog.groupNavigationPreferences[index] = .init(workspaceID: workspaceID, groupID: groupID, machineIDs: machineIDs)
                } else {
                    guard catalog.groupNavigationPreferences.count < Self.navigationPreferenceLimit else {
                        throw FTError.limit("store.navigation_preferences")
                    }
                    catalog.groupNavigationPreferences.append(.init(workspaceID: workspaceID, groupID: groupID, machineIDs: machineIDs))
                }
            } else if let index {
                catalog.groupNavigationPreferences.remove(at: index)
            }
            try Task.checkCancellation()
            // A reopened sheet can already show a choice whose last write
            // failed to synchronize. A save must confirm that choice on disk.
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
            return navigationPreferences(workspaceID, catalog: catalog)
        }
    }

    private func navigationPreferences(_ workspaceID: UUID, catalog: Catalog) -> WorkspaceNavigationPreferences {
        .init(machineOrderOverrides: Dictionary(uniqueKeysWithValues: catalog.groupNavigationPreferences
            .filter { $0.workspaceID == workspaceID }.map { ($0.groupID, $0.machineIDs) }))
    }

    private func reconcileNavigationPreferences(workspaceID: UUID, document: WorkspaceDocument, catalog: inout Catalog) {
        let preferences = navigationPreferences(workspaceID, catalog: catalog)
        let groups = Dictionary(uniqueKeysWithValues: document.groups.map { ($0.id, $0) })
        catalog.groupNavigationPreferences = catalog.groupNavigationPreferences.compactMap { preference in
            guard preference.workspaceID == workspaceID else { return preference }
            guard let group = groups[preference.groupID] else { return nil }
            return .init(workspaceID: workspaceID, groupID: group.id, machineIDs: preferences.machineOrder(for: group))
        }
    }

    /// All readiness decisions describe the same durable revision and actual
    /// protected-key availability, including persisted negative trust.
    public func loadWithReadiness(support: WorkspaceDocument.RouteSupport = .offlineOnly) throws
        -> [(workspace: InstalledWorkspace, credentialIDs: Set<String>, routes: [WorkspaceDocument.RouteReadiness])] {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return try catalog.workspaces.map { saved in
                let available = try availableCredentials(saved, catalog: catalog)
                return (saved, available, try readiness(document: saved.document(), workspaceID: saved.id,
                    available: available, findings: saved.findings, catalog: catalog, support: support))
            }
        }
    }

    /// Evaluate included and reusable local identities with the replacement
    /// decision under one lease. A public document has no transfer ID or keys.
    public func previewImport(_ archive: AirGapArchive, envelopeDigest: Data, transferID: Data? = nil,
                              support: WorkspaceDocument.RouteSupport = .offlineOnly) throws
        -> (assessment: WorkspaceImportAssessment, routes: [WorkspaceDocument.RouteReadiness]) {
        try validateIdentity(envelopeDigest, transferID: transferID)
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let document = archive.workspace
            let review = try assessment(document, envelopeDigest: envelopeDigest, transferID: transferID, catalog: catalog,
                                        portability: archive.portability)
            var identities = Set(try reusableCredentialAccounts(for: document, preferredWorkspace: review.existingWorkspace,
                                                               catalog: catalog).keys)
            let included = Set(archive.keys.map(\.credentialID))
            identities.formUnion(document.credentials.filter { included.contains($0.id) }.map(CredentialIdentity.init))
            var available = Set(document.credentials.filter { identities.contains(CredentialIdentity($0)) }.map(\.id))
            if let saved = review.existingWorkspace {
                let localIDs = Set(saved.deviceKeys.map(\.id))
                available.formUnion(try availableCredentials(saved, catalog: catalog).intersection(localIDs))
            }
            let withDeviceKeys = try WorkspaceDeviceKeyOverlay.document(imported: document,
                keys: review.existingWorkspace?.deviceKeys ?? [],
                assignments: review.existingWorkspace?.deviceKeyAssignments ?? [])
            let trusted = try WorkspaceHostKeyOverlay.document(effective: withDeviceKeys, imported: document,
                pins: review.existingWorkspace?.hostKeyPins ?? [])
            let renewals = try WorkspaceCertificateRenewalOverlay.retained(
                review.existingWorkspace?.certificateRenewals ?? [], in: document)
            let effective = try WorkspaceCertificateRenewalOverlay.document(effective: trusted, imported: document,
                renewals: renewals)
            return (review, try readiness(document: effective, workspaceID: review.existingWorkspace?.id,
                available: available,
                findings: archive.portability.map { .init(entityID: $0.entityID, setting: $0.setting, disposition: $0.disposition, reason: $0.reason) },
                catalog: catalog, support: support, sourceDocument: document))
        }
    }

    public func assessImport(_ document: WorkspaceDocument, envelopeDigest: Data,
                             transferID: Data) throws -> WorkspaceImportAssessment {
        try validateIdentity(envelopeDigest, transferID: transferID)
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return try assessment(document, envelopeDigest: envelopeDigest, transferID: transferID, catalog: catalog)
        }
    }

    /// Review uses the same durable history checked again by install. An old
    /// recording cannot become a new export merely because another one replaced it.
    public func preview(_ document: WorkspaceDocument, envelopeDigest: Data, transferID: Data? = nil) throws -> WorkspaceReimportReview {
        try validateIdentity(envelopeDigest, transferID: transferID)
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let review = try assessment(document, envelopeDigest: envelopeDigest, transferID: transferID, catalog: catalog)
            return .init(expectedRevision: review.existingWorkspace?.revision, removesMachines: review.removesMachines,
                         isRollback: review.requiresRollbackApproval,
                         preservedHostRevocationCount: review.preservedHostRevocationCount,
                         preservedHostRevocationSourceCount: review.preservedHostRevocationSourceCount,
                         preservedHostRequirementCount: review.preservedHostRequirementCount,
                         firstAcceptedRevision: review.firstAcceptedRevision,
                         changeReview: review.changeReview, requiresSourceAssociation: review.requiresSourceAssociation)
        }
    }

    public func install(_ archive: AirGapArchive, envelopeDigest: Data, transferID: Data,
                        expectedRevision: UUID?, sourceAndContentsConfirmed: Bool,
                        allowMachineRemoval: Bool = false, allowHistoricalRollback: Bool = false,
                        securityChangesConfirmed: Bool = false,
                        associateWithExistingWorkspace: Bool = false) throws -> WorkspaceImportReceipt {
        try install(archive, envelopeDigest: envelopeDigest, expectedRevision: expectedRevision,
                    sourceAndContentsConfirmed: sourceAndContentsConfirmed, allowMachineRemoval: allowMachineRemoval,
                    allowRollback: allowHistoricalRollback, transferID: transferID,
                    securityChangesConfirmed: securityChangesConfirmed,
                    associateWithExistingWorkspace: associateWithExistingWorkspace)
    }

    /// The approval is a local UI decision, never a flag decoded from a package.
    /// expectedRevision is captured when previewing this exact exporter/workspace.
    public func install(_ archive: AirGapArchive, envelopeDigest: Data,
                        expectedRevision: UUID?, sourceAndContentsConfirmed: Bool,
                        allowMachineRemoval: Bool = false, allowRollback: Bool = false,
                        transferID: Data? = nil, securityChangesConfirmed: Bool = false,
                        associateWithExistingWorkspace: Bool = false) throws -> WorkspaceImportReceipt {
        guard sourceAndContentsConfirmed, envelopeDigest.count == 32 else { throw WorkspaceStoreError.reviewRequired }
        try validateIdentity(envelopeDigest, transferID: transferID)
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let document = archive.workspace
            let index = try catalog.workspaces.firstIndex {
                let prior = try $0.document()
                return prior.exporterID == document.exporterID && prior.id == document.id
            }
            let old = index.map { catalog.workspaces[$0] }
            guard old?.revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
            let rollback = try checkHistory(document, digest: envelopeDigest, transferID: transferID, old: old, catalog: catalog)
            guard !rollback || allowRollback else { throw WorkspaceStoreError.rollbackNeedsApproval }
            var historyUpdated = false
            if let transferID, let historyIndex = catalog.acceptedImports.firstIndex(where: {
                $0.exporterID == document.exporterID && $0.bundleID == document.bundleID && $0.transferID == nil
            }) {
                catalog.acceptedImports[historyIndex].transferID = transferID
                historyUpdated = true
            }
            guard !document.credentials.contains(where: { catalog.revokedFingerprints.contains($0.fingerprint) }) else {
                throw WorkspaceStoreError.revokedIdentity
            }
            if let old {
                let previous = try old.importedDocument()
                let oldIDs = Set(previous.machines.map(\.id))
                guard allowMachineRemoval || oldIDs.isSubset(of: Set(document.machines.map(\.id))) else {
                    throw WorkspaceStoreError.removalNeedsApproval
                }
                guard associateWithExistingWorkspace || acceptedImport(document, catalog: catalog) != nil else {
                    throw WorkspaceStoreError.sourceReplacementNeedsApproval
                }
                // Recompute under the storage lease. A review of a cosmetic
                // update must never authorize a different security replacement.
                let changes = try WorkspaceChangeReview(previous: previous, incoming: document,
                    previousPortability: old.findings.map {
                        .init(entityID: $0.entityID, setting: $0.setting, disposition: $0.disposition, reason: $0.reason)
                    }, incomingPortability: archive.portability)
                guard securityChangesConfirmed || !changes.requiresSecurityApproval else {
                    throw WorkspaceStoreError.securityChangesNeedApproval
                }
            } else if catalog.workspaces.count >= 32 { throw FTError.limit("store.workspaces") }

            let references = Dictionary(uniqueKeysWithValues: document.credentials.map { ($0.id, $0) })
            var accounts = try reusableCredentialAccounts(for: document, preferredWorkspace: old, catalog: catalog)
            // Derive every incoming identity with the production primitive
            // before changing any reusable item's public metadata. Archive
            // construction through another provider is not private-key proof.
            let importedIdentities = try archive.keys.map { key -> (CredentialIdentity, SSHPublicIdentity) in
                try Task.checkCancellation()
                guard let credential = references[key.credentialID] else { throw FTError.malformed("store.key_reference") }
                try key.validateCertificates(in: document)
                let identity = try SSHUserAuthenticationSigner.publicIdentity(privateContainer: key.container)
                guard identity.blob == key.publicBlob, identity.algorithm == credential.algorithm,
                      identity.fingerprint == credential.fingerprint else { throw SSHAuthenticationError.identityMismatch }
                return (CredentialIdentity(credential), identity)
            }
            for (identity, publicIdentity) in importedIdentities {
                guard let account = accounts[identity] else { continue }
                try Task.checkCancellation()
                if let existing = try vault.publicIdentity(account: account) {
                    guard existing == publicIdentity else { throw SSHAuthenticationError.identityMismatch }
                } else if try vault.enrichPublicIdentity(account: account, identity: publicIdentity) {
                    guard try vault.publicIdentity(account: account) == publicIdentity else { throw FTError.storage }
                }
            }
            // Enrichment grants no route or signing authority and creates or
            // retires no private account. Its idempotent public-only mutation
            // leaves journal ownership unchanged, including an exact reimport.
            // Failure preserves the prior catalog; retry reads actual metadata.
            try Task.checkCancellation()
            if let old, old.envelopeDigest == envelopeDigest {
                guard old.manifest == document.raw else { throw WorkspaceStoreError.corruptStore }
                let reusableBindings = credentialBindings(for: document, accounts: accounts)
                let priorIdentities = Set(old.bindings.compactMap { binding -> CredentialIdentity? in
                    guard let credential = references[binding.credentialID] else { return nil }
                    let identity = CredentialIdentity(credential)
                    return accounts[identity] == binding.account ? identity : nil
                })
                // Legacy bindings may name only one alias of a public identity.
                // Preserve that already usable, idempotent representation.
                let availabilityUnchanged = priorIdentities == Set(accounts.keys)
                let includedKeysAvailable = archive.keys.allSatisfy { key in
                    references[key.credentialID].map { accounts[CredentialIdentity($0)] != nil } == true
                }
                if !historyUpdated, availabilityUnchanged, includedKeysAvailable {
                    // An identical recording stays idempotent, but its import
                    // is still offline. Do not inherit an earlier Connect action.
                    var held = old
                    held.connectLater = true
                    if let index, !old.connectLater {
                        catalog.workspaces[index] = held
                        try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
                    }
                    return receipt(held, requested: document.credentials.map(\.id),
                                   available: Set(reusableBindings.map(\.credentialID)), cleanupPending: false)
                }
                // The exact same public document may now resolve a key imported
                // through another workspace. Publish those reviewed bindings in
                // the normal transaction instead of returning a stale receipt.
            }

            let transaction = UUID(), revision = UUID()
            let prefix = "ft-import:\(transaction.uuidString):"
            var creations: [(account: String, material: Data, fingerprint: String)] = []
            for key in archive.keys {
                guard let credential = references[key.credentialID] else { throw FTError.malformed("store.key_reference") }
                let identity = CredentialIdentity(credential)
                if accounts[identity] == nil {
                    let account = prefix + String(creations.count)
                    accounts[identity] = account
                    creations.append((account, key.container, credential.fingerprint))
                }
            }
            // A shared public identity can satisfy several manifest aliases without
            // making duplicate Keychain items or weakening route-specific policy.
            let deviceKeys = old?.deviceKeys ?? []
            let deviceIDs = Set(deviceKeys.map(\.id))
            let deviceBindings = old?.bindings.filter { deviceIDs.contains($0.credentialID) } ?? []
            let bindings = credentialBindings(for: document, accounts: accounts) + deviceBindings
            // A route omitted by a newer export may return in an older backup
            // or a later group. Keep its local choice as a bounded tombstone so
            // its copied Mac identity cannot silently become active again.
            let deviceAssignments = old?.deviceKeyAssignments ?? []
            let installed = InstalledWorkspace(id: old?.id ?? UUID(), revision: revision, manifest: document.raw,
                envelopeDigest: envelopeDigest, bindings: bindings,
                inactiveSettings: archive.annotations.map { .init(entityID: $0.entityID, setting: $0.setting, original: $0.original) },
                findings: archive.portability.map { .init(entityID: $0.entityID, setting: $0.setting, disposition: $0.disposition, reason: $0.reason) },
                connectLater: true, deviceKeys: deviceKeys, deviceKeyAssignments: deviceAssignments,
                hostKeyPins: old?.hostKeyPins ?? [],
                certificateRenewals: try WorkspaceCertificateRenewalOverlay.retained(old?.certificateRenewals ?? [], in: document))
            let effectiveReferences = Dictionary(uniqueKeysWithValues: try installed.document().credentials.map { ($0.id, $0) })
            if acceptedImport(document, catalog: catalog) == nil {
                guard catalog.acceptedImports.count < Self.importHistoryLimit else { throw WorkspaceStoreError.importHistoryFull }
                catalog.acceptedImports.append(.init(exporterID: document.exporterID, workspaceID: document.id,
                    bundleID: document.bundleID, transferID: transferID, envelopeDigest: envelopeDigest, firstAcceptedRevision: revision))
            }
            // Preserve endpoint-wide negative decisions as well as mandatory
            // policy tied to this workspace's effective trust aliases. Neither
            // renamed routes nor older recordings can erase accepted denials.
            for trust in document.hostTrust {
                for key in trust.revokedKeys {
                    catalog.hostRevocations.insert(.init(host: trust.host, port: trust.port, key: key))
                    catalog.scopedHostRevocations.insert(.init(workspaceID: installed.id, scope: trust.canonicalTrustScope, key: key))
                    guard catalog.hostRevocations.count <= Self.hostRevocationLimit,
                          catalog.scopedHostRevocations.count <= Self.scopedHostRevocationLimit else { throw FTError.limit("store.host_revocations") }
                }
                for capability in trust.requiredPolicyRequirements {
                    catalog.hostRequirements.insert(.init(workspaceID: installed.id, scope: trust.canonicalTrustScope, capability: capability))
                    guard catalog.hostRequirements.count <= Self.hostRequirementLimit else { throw FTError.limit("store.host_requirements") }
                }
                if trust.algorithmPolicy.isConstrained {
                    if let index = catalog.hostAlgorithmPolicies.firstIndex(where: {
                        $0.workspaceID == installed.id && $0.scope == trust.canonicalTrustScope
                    }) {
                        let previous = catalog.hostAlgorithmPolicies[index]
                        catalog.hostAlgorithmPolicies[index] = .init(workspaceID: installed.id, scope: previous.scope,
                            policy: previous.policy.intersecting(trust.algorithmPolicy))
                    } else {
                        guard catalog.hostAlgorithmPolicies.count < Self.hostAlgorithmPolicyLimit else { throw FTError.limit("store.host_algorithm_policies") }
                        catalog.hostAlgorithmPolicies.append(.init(workspaceID: installed.id, scope: trust.canonicalTrustScope,
                            policy: trust.algorithmPolicy))
                    }
                }
                let revocationSources = try document.hostRevocationSources(forTrustID: trust.id)
                if !revocationSources.isEmpty {
                    for source in revocationSources {
                        let key = WorkspaceDocument.revocationSnapshotKey(source)
                        if let prior = catalog.hostRevocationSources.first(where: {
                            $0.workspaceID == installed.id && WorkspaceDocument.revocationSnapshotKey($0.source) == key
                        }) {
                            guard WorkspaceDocument.sameRevocationSnapshot(prior.source, source) else {
                                throw FTError.malformed("trust.revocation_source_conflict")
                            }
                        } else {
                            guard catalog.hostRevocationSources.count < Self.hostRevocationSourceLimit else {
                                throw FTError.limit("store.host_revocation_sources")
                            }
                            catalog.hostRevocationSources.append(.init(workspaceID: installed.id, source: source))
                        }
                    }
                    let index = catalog.hostRevocationSourceScopes.firstIndex {
                        $0.workspaceID == installed.id && $0.scope == trust.canonicalTrustScope
                    }
                    let keys = Set(index.map { catalog.hostRevocationSourceScopes[$0].sourceKeys } ?? [])
                        .union(revocationSources.map(WorkspaceDocument.revocationSnapshotKey)).sorted()
                    guard keys.count <= 256 else { throw FTError.limit("store.host_revocation_history") }
                    let retained = ScopedHostRevocationSources(workspaceID: installed.id,
                        scope: trust.canonicalTrustScope, sourceKeys: keys)
                    if let index { catalog.hostRevocationSourceScopes[index] = retained }
                    else {
                        guard catalog.hostRevocationSourceScopes.count < Self.hostRevocationScopeLimit else {
                            throw FTError.limit("store.host_revocation_scopes")
                        }
                        catalog.hostRevocationSourceScopes.append(retained)
                    }
                }
            }
            // Check the complete accumulated union before publishing any part
            // of this import. History capacity cannot discard older denials.
            let retainedSources = try hostRevocationSources(installed.id, catalog: catalog)
            for trust in document.hostTrust {
                _ = try document.hostRevocationPolicy(forTrustID: trust.id, additional: retainedSources)
            }
            if let index { catalog.workspaces[index] = installed } else { catalog.workspaces.append(installed) }
            reconcileNavigationPreferences(workspaceID: installed.id, document: document, catalog: &catalog)
            let next = try encode(catalog, limit: Self.catalogLimit)
            let retained = Set(bindings.map(\.account))
            let retired = Set(old?.bindings.map(\.account) ?? []).subtracting(retained).sorted()
            let journal = Journal(transaction: transaction, targetRevision: revision,
                                  newAccounts: creations.map(\.account), retiredAccounts: retired)
            // Record the full intended ownership set BEFORE the first Keychain call.
            // Even an insert that throws after taking effect is recoverable.
            try persistence.write(encode(journal, limit: Self.journalLimit), to: .journal)
            do {
                for (account, material, fingerprint) in creations {
                    try Task.checkCancellation()
                    try vault.create(account: account, privateContainer: material, fingerprint: fingerprint)
                }
                for binding in bindings {
                    let protectedFingerprint = try vault.fingerprint(account: binding.account)
                    // A passcode reset can remove a phone key. Preserve its
                    // public identity and explicit choice as unavailable instead
                    // of falling back to an imported key or rejecting other hosts.
                    if deviceIDs.contains(binding.credentialID), protectedFingerprint == nil { continue }
                    guard protectedFingerprint == binding.fingerprint else { throw FTError.storage }
                    if let identity = try vault.publicIdentity(account: binding.account) {
                        guard identity.fingerprint == binding.fingerprint,
                              identity.algorithm == effectiveReferences[binding.credentialID]?.algorithm else { throw FTError.storage }
                    }
                }
                try Task.checkCancellation()
                try persistence.write(next, to: .catalog)
            } catch {
                // Neither errors nor task cancellation prove publication failed.
                // Read the actual durable catalog before considering key cleanup.
                do {
                    var actual = try readCatalog()
                    try recover(catalog: &actual)
                } catch { throw WorkspaceStoreError.recoveryRequired }
                throw error
            }
            // After publication, cancellation cannot turn success into rollback.
            // Failed journal cleanup is reported without repeating key insertion.
            var cleanupPending = false
            do { try recover(catalog: &catalog) } catch { cleanupPending = true }
            return receipt(installed, requested: document.credentials.map(\.id),
                           available: Set(bindings.map(\.credentialID)), cleanupPending: cleanupPending)
        }
    }

    /// Select an existing public reference before opening a file or prompting
    /// for its passphrase. No file contents or private material enter the review.
    public func reviewCredentialImport(workspaceID: UUID, expectedRevision: UUID,
                                       credentialID: String) throws -> WorkspaceCredentialImportReview {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
                  saved.revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
            let document = try saved.document()
            guard let credential = document.credentials.first(where: { $0.id == credentialID }) else {
                throw WorkspaceStoreError.staleReview
            }
            guard !catalog.revokedFingerprints.contains(credential.fingerprint) else {
                throw WorkspaceStoreError.revokedIdentity
            }
            let identity = CredentialIdentity(credential)
            return .init(id: UUID(), workspaceID: saved.id, expectedRevision: saved.revision,
                workspaceName: document.name, credential: credential,
                credentialIDs: document.credentials.filter { CredentialIdentity($0) == identity }.map(\.id),
                owner: credentialImportOwner)
        }
    }

    /// Install a deliberately selected, unlocked OpenSSH key for this exact
    /// saved public reference. The caller's final consent follows selection and
    /// unlocking, and must be retired on cancellation or loss of foreground.
    ///
    /// This transaction changes only the selected identity's local bindings and
    /// local revision. It preserves the accepted manifest, import history, trust,
    /// portability findings and connection preferences, and starts no network
    /// activity. A thrown storage write may have published: reload the store to
    /// reconcile it before reporting whether the key was installed.
    public func importCredential(_ key: PrivateKeyRecord, review: WorkspaceCredentialImportReview,
                                 confirmedByUser: Bool) throws -> WorkspaceCredentialImportReceipt {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        guard review.owner == credentialImportOwner else { throw WorkspaceStoreError.staleReview }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let index = catalog.workspaces.firstIndex(where: { $0.id == review.workspaceID }),
                  catalog.workspaces[index].revision == review.expectedRevision else {
                throw WorkspaceStoreError.staleReview
            }
            let saved = catalog.workspaces[index], document = try saved.document()
            guard let credential = document.credentials.first(where: { $0.id == review.credential.id }),
                  credential.algorithm == review.credential.algorithm,
                  credential.fingerprint == review.credential.fingerprint,
                  key.credentialID == credential.id else { throw WorkspaceStoreError.staleReview }
            guard !catalog.revokedFingerprints.contains(credential.fingerprint) else {
                throw WorkspaceStoreError.revokedIdentity
            }
            try key.validateCertificates(in: document)
            let identity = CredentialIdentity(credential)
            let aliases = document.credentials.filter { CredentialIdentity($0) == identity }.map(\.id)
            guard aliases == review.credentialIDs else { throw WorkspaceStoreError.staleReview }
            // Never trust a caller-supplied public blob or a custom crypto
            // provider's unlock result as proof of the actual private identity.
            let proven = try SSHUserAuthenticationSigner.publicIdentity(privateContainer: key.container)
            guard proven.blob == key.publicBlob, proven.algorithm == credential.algorithm,
                  proven.fingerprint == credential.fingerprint else { throw SSHAuthenticationError.identityMismatch }
            try Task.checkCancellation()
            let reusable = try reusableCredentialAccounts(for: document, preferredWorkspace: saved,
                                                          catalog: catalog)[identity]
            if let reusable {
                if let existing = try vault.publicIdentity(account: reusable) {
                    guard existing == proven else { throw SSHAuthenticationError.identityMismatch }
                } else if try vault.enrichPublicIdentity(account: reusable, identity: proven) {
                    guard try vault.publicIdentity(account: reusable) == proven else { throw FTError.storage }
                }
                try Task.checkCancellation()
                if aliases.allSatisfy({ id in saved.bindings.contains {
                    $0.credentialID == id && $0.fingerprint == credential.fingerprint && $0.account == reusable
                } }) {
                    return .init(workspace: saved, credentialIDs: aliases, cleanupPending: false)
                }
            }

            let transaction = UUID(), revision = UUID()
            let account = reusable ?? "ft-import:\(transaction.uuidString):0"
            let selectedIDs = Set(aliases)
            let previous = Dictionary(uniqueKeysWithValues: saved.bindings.map { ($0.credentialID, $0) })
            let bindings: [InstalledWorkspace.Binding] = document.credentials.compactMap { reference in
                if selectedIDs.contains(reference.id) {
                    return .init(credentialID: reference.id, fingerprint: reference.fingerprint, account: account)
                }
                return previous[reference.id]
            }
            let repaired = InstalledWorkspace(id: saved.id, revision: revision, manifest: saved.manifest,
                envelopeDigest: saved.envelopeDigest, bindings: bindings,
                inactiveSettings: saved.inactiveSettings, findings: saved.findings, connectLater: saved.connectLater,
                deviceKeys: saved.deviceKeys, deviceKeyAssignments: saved.deviceKeyAssignments,
                hostKeyPins: saved.hostKeyPins, certificateRenewals: saved.certificateRenewals)
            catalog.workspaces[index] = repaired
            let next = try encode(catalog, limit: Self.catalogLimit)
            let retained = Set(bindings.map(\.account))
            let journal = Journal(transaction: transaction, targetRevision: revision,
                newAccounts: reusable == nil ? [account] : [],
                retiredAccounts: Set(saved.bindings.map(\.account)).subtracting(retained).sorted())
            try Task.checkCancellation()
            // Journal ownership precedes the first protected-item insertion.
            // Recovery also preserves retired accounts used by other workspaces.
            try persistence.write(encode(journal, limit: Self.journalLimit), to: .journal)
            do {
                try Task.checkCancellation()
                if reusable == nil {
                    try vault.create(account: account, privateContainer: key.container, fingerprint: credential.fingerprint)
                }
                guard try vault.fingerprint(account: account) == credential.fingerprint else { throw FTError.storage }
                if let stored = try vault.publicIdentity(account: account), stored != proven {
                    throw SSHAuthenticationError.identityMismatch
                }
                try Task.checkCancellation()
                try persistence.write(next, to: .catalog)
            } catch {
                // Publication may have happened before the write failed. The
                // existing durable recovery path decides which account survives.
                do {
                    var actual = try readCatalog()
                    try recover(catalog: &actual)
                } catch { throw WorkspaceStoreError.recoveryRequired }
                throw error
            }
            var cleanupPending = false
            do { try recover(catalog: &catalog) } catch { cleanupPending = true }
            return .init(workspace: repaired, credentialIDs: aliases, cleanupPending: cleanupPending)
        }
    }

    /// Generate and protect an independent Ed25519 identity without connecting,
    /// enrolling it remotely, or changing a route. Existing live authorizations
    /// keep their revision: no route references this new identity yet.
    public func createDeviceKey(workspaceID: UUID, expectedRevision: UUID,
                                confirmedByUser: Bool) throws -> WorkspaceDeviceKeyReceipt {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let index = catalog.workspaces.firstIndex(where: { $0.id == workspaceID }),
                  catalog.workspaces[index].revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
            let saved = catalog.workspaces[index]
            guard saved.deviceKeys.count < WorkspaceDeviceKeyOverlay.keyLimit,
                  try saved.document().credentials.count < 256 else { throw FTError.limit("device_key.identities") }
            var generated = try WorkspaceDeviceKey.generate()
            defer { generated.container.resetBytes(in: 0..<generated.container.count) }
            let key = generated.key
            guard !catalog.revokedFingerprints.contains(key.fingerprint) else { throw WorkspaceStoreError.revokedIdentity }
            let transaction = UUID(), account = "ft-import:\(transaction.uuidString):0"
            let installed = InstalledWorkspace(id: saved.id, revision: saved.revision, manifest: saved.manifest,
                envelopeDigest: saved.envelopeDigest,
                bindings: saved.bindings + [.init(credentialID: key.id, fingerprint: key.fingerprint, account: account)],
                inactiveSettings: saved.inactiveSettings, findings: saved.findings, connectLater: saved.connectLater,
                deviceKeys: saved.deviceKeys + [key], deviceKeyAssignments: saved.deviceKeyAssignments,
                hostKeyPins: saved.hostKeyPins, certificateRenewals: saved.certificateRenewals)
            _ = try installed.document()
            catalog.workspaces[index] = installed
            let next = try encode(catalog, limit: Self.catalogLimit)
            let journal = Journal(transaction: transaction, targetRevision: saved.revision,
                                  newAccounts: [account], retiredAccounts: [])
            try Task.checkCancellation()
            // The same crash-recovery contract as imported keys: journal first,
            // protected item next, public catalog last; read back ambiguous writes.
            try persistence.write(encode(journal, limit: Self.journalLimit), to: .journal)
            do {
                try Task.checkCancellation()
                try vault.create(account: account, privateContainer: generated.container, fingerprint: key.fingerprint)
                guard try vault.fingerprint(account: account) == key.fingerprint else { throw FTError.storage }
                if let identity = try vault.publicIdentity(account: account), identity.blob != key.publicBlob {
                    throw SSHAuthenticationError.identityMismatch
                }
                try Task.checkCancellation()
                try persistence.write(next, to: .catalog)
            } catch {
                do {
                    var actual = try readCatalog()
                    try recover(catalog: &actual)
                } catch { throw WorkspaceStoreError.recoveryRequired }
                throw error
            }
            var cleanupPending = false
            do { try recover(catalog: &catalog) } catch { cleanupPending = true }
            return .init(workspace: installed, key: key, cleanupPending: cleanupPending)
        }
    }

    /// Opening a public report changes no credential choice, trust decision, or
    /// connection approval. Its unsigned observations are matched only against
    /// the exact local phone key and paths in the current imported workspace.
    public func reviewEnrollmentResults(workspaceID: UUID, expectedRevision: UUID,
                                        credentialID: String, data: Data) throws -> WorkspaceKeyEnrollmentReportReview {
        guard !data.isEmpty, data.count <= WorkspaceKeyEnrollmentJournal.maximumBytes else {
            throw FTError.limit("enrollment.journal_bytes")
        }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return try makeEnrollmentReportReview(workspaceID: workspaceID, expectedRevision: expectedRevision,
                credentialID: credentialID, data: data, catalog: catalog)
        }
    }

    /// Publish every explicitly selected route in one catalog transaction and
    /// one authorization revision. The UI retires existing workspace owners
    /// before calling this. Unselected choices and the authenticated manifest
    /// remain intact; a fresh deliberate Connect is required after publication.
    /// A thrown write may already have published, so reload before retrying.
    public func applyEnrollmentResults(_ review: WorkspaceKeyEnrollmentReportReview,
                                       routeIDs: Set<String>, confirmedByUser: Bool) throws -> InstalledWorkspace {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        guard review.owner == enrollmentReportOwner else { throw WorkspaceStoreError.staleReview }
        guard !routeIDs.isEmpty else { throw WorkspaceKeyEnrollmentReportError.noSelection }
        guard routeIDs.count <= WorkspaceDeviceKeyOverlay.assignmentLimit else {
            throw FTError.limit("device_key.assignments")
        }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let current = try makeEnrollmentReportReview(workspaceID: review.workspaceID,
                expectedRevision: review.expectedRevision, credentialID: review.key.id,
                data: review.reportData, catalog: catalog)
            guard current.reportDigest == review.reportDigest, current.requestID == review.requestID,
                  current.key == review.key, current.routes == review.routes,
                  current.unmatchedObservations == review.unmatchedObservations else {
                throw WorkspaceStoreError.staleReview
            }
            let selectable = Set(current.routes.filter(\.canAssign).map(\.id))
            guard routeIDs.isSubset(of: selectable) else {
                throw WorkspaceKeyEnrollmentReportError.unavailableSelection
            }
            guard let index = catalog.workspaces.firstIndex(where: { $0.id == review.workspaceID }) else {
                throw WorkspaceStoreError.staleReview
            }
            let saved = catalog.workspaces[index], imported = try saved.importedDocument()
            let replacements = try WorkspaceDeviceKeyOverlay.assignments(routeIDs: routeIDs,
                credentialID: current.key.id, in: imported)
            let assignments = saved.deviceKeyAssignments.filter { !routeIDs.contains($0.routeID) } + replacements
            guard assignments.count <= WorkspaceDeviceKeyOverlay.assignmentLimit else {
                throw FTError.limit("device_key.assignments")
            }
            let installed = InstalledWorkspace(id: saved.id, revision: UUID(), manifest: saved.manifest,
                envelopeDigest: saved.envelopeDigest, bindings: saved.bindings,
                inactiveSettings: saved.inactiveSettings, findings: saved.findings, connectLater: true,
                deviceKeys: saved.deviceKeys, deviceKeyAssignments: assignments, hostKeyPins: saved.hostKeyPins,
                certificateRenewals: saved.certificateRenewals)
            _ = try installed.document()
            catalog.workspaces[index] = installed
            let next = try encode(catalog, limit: Self.catalogLimit)
            try Task.checkCancellation()
            try persistence.write(next, to: .catalog)
            return installed
        }
    }

    private func makeEnrollmentReportReview(workspaceID: UUID, expectedRevision: UUID,
        credentialID: String, data: Data, catalog: Catalog) throws -> WorkspaceKeyEnrollmentReportReview {
        guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
              saved.revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
        let imported = try saved.importedDocument()
        var blocked = WorkspacePortabilityPolicy.blockedRouteIDs(in: imported,
            requiredEntityIDs: Set(saved.findings.filter { $0.disposition == 1 }.map(\.entityID)))
        let rejected = hostRevocations(workspaceID, document: imported, catalog: catalog)
        let requirements = hostRequirements(workspaceID, catalog: catalog)
        for route in imported.routes {
            guard let trust = imported.hostTrust.first(where: { $0.id == route.trustID }) else {
                throw WorkspaceStoreError.corruptStore
            }
            if !(rejected[trust.canonicalTrustScope] ?? []).isEmpty
                || !(requirements[trust.canonicalTrustScope] ?? []).isEmpty {
                blocked.insert(route.id)
            }
        }
        let review = try WorkspaceKeyEnrollmentReportReview(workspace: saved, credentialID: credentialID,
            data: data, owner: enrollmentReportOwner, blockedRouteIDs: blocked)
        guard !catalog.revokedFingerprints.contains(review.key.fingerprint) else {
            throw WorkspaceStoreError.revokedIdentity
        }
        guard let binding = saved.bindings.first(where: { $0.credentialID == review.key.id }),
              binding.fingerprint == review.key.fingerprint,
              try vault.fingerprint(account: binding.account) == review.key.fingerprint else {
            throw SSHAuthenticationError.unavailable
        }
        if let identity = try vault.publicIdentity(account: binding.account), identity.blob != review.key.publicBlob {
            throw SSHAuthenticationError.identityMismatch
        }
        return review
    }

    /// After the person independently enrolls the public key, choose it for one
    /// exact route. This replaces that route's imported key candidates, preserves
    /// its allowed methods and host policy, and advances authorization revision.
    /// The UI must retire its old live workspace owners before this operation.
    public func assignDeviceKey(workspaceID: UUID, expectedRevision: UUID, credentialID: String,
                                routeID: String, confirmedByUser: Bool) throws -> InstalledWorkspace {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let index = catalog.workspaces.firstIndex(where: { $0.id == workspaceID }),
                  catalog.workspaces[index].revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
            let saved = catalog.workspaces[index], imported = try saved.importedDocument()
            guard let key = saved.deviceKeys.first(where: { $0.id == credentialID }),
                  let route = imported.routes.first(where: { $0.id == routeID }) else { throw WorkspaceStoreError.staleReview }
            guard WorkspaceDeviceKeyOverlay.canAssign(route, in: imported) else {
                throw FTError.unsupported("device_key.route_policy")
            }
            guard !catalog.revokedFingerprints.contains(key.fingerprint) else { throw WorkspaceStoreError.revokedIdentity }
            guard let binding = saved.bindings.first(where: { $0.credentialID == credentialID }),
                  try vault.fingerprint(account: binding.account) == key.fingerprint else { throw SSHAuthenticationError.unavailable }
            if let identity = try vault.publicIdentity(account: binding.account), identity.blob != key.publicBlob {
                throw SSHAuthenticationError.identityMismatch
            }
            let assignment = WorkspaceDeviceKeyAssignment(routeID: routeID, credentialID: credentialID,
                sourceWitness: try WorkspaceDeviceKeyOverlay.witness(routeID: routeID, in: imported))
            if saved.deviceKeyAssignments.contains(assignment) { return saved }
            let assignments = saved.deviceKeyAssignments.filter { $0.routeID != routeID } + [assignment]
            guard assignments.count <= WorkspaceDeviceKeyOverlay.assignmentLimit else { throw FTError.limit("device_key.assignments") }
            let installed = InstalledWorkspace(id: saved.id, revision: UUID(), manifest: saved.manifest,
                envelopeDigest: saved.envelopeDigest, bindings: saved.bindings,
                inactiveSettings: saved.inactiveSettings, findings: saved.findings, connectLater: saved.connectLater,
                deviceKeys: saved.deviceKeys, deviceKeyAssignments: assignments, hostKeyPins: saved.hostKeyPins,
                certificateRenewals: saved.certificateRenewals)
            _ = try installed.document()
            catalog.workspaces[index] = installed
            let next = try encode(catalog, limit: Self.catalogLimit)
            try Task.checkCancellation()
            try persistence.write(next, to: .catalog)
            return installed
        }
    }

    /// Explicitly restore the imported route's original key candidates. This is
    /// a local authentication-policy change, never remote key removal/revocation.
    public func removeDeviceKeyAssignment(workspaceID: UUID, expectedRevision: UUID, routeID: String,
                                         confirmedByUser: Bool) throws -> InstalledWorkspace {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let index = catalog.workspaces.firstIndex(where: { $0.id == workspaceID }),
                  catalog.workspaces[index].revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
            let saved = catalog.workspaces[index]
            let assignments = saved.deviceKeyAssignments.filter { $0.routeID != routeID }
            guard assignments.count != saved.deviceKeyAssignments.count else { return saved }
            let installed = InstalledWorkspace(id: saved.id, revision: UUID(), manifest: saved.manifest,
                envelopeDigest: saved.envelopeDigest, bindings: saved.bindings,
                inactiveSettings: saved.inactiveSettings, findings: saved.findings, connectLater: saved.connectLater,
                deviceKeys: saved.deviceKeys, deviceKeyAssignments: assignments, hostKeyPins: saved.hostKeyPins,
                certificateRenewals: saved.certificateRenewals)
            _ = try installed.document()
            catalog.workspaces[index] = installed
            let next = try encode(catalog, limit: Self.catalogLimit)
            try Task.checkCancellation()
            try persistence.write(next, to: .catalog)
            return installed
        }
    }

    /// Inspect one deliberately selected public certificate for an existing
    /// imported subject and issuer. No Keychain read, signing, or connection is
    /// performed. The scene must discard this review when it loses foreground.
    public func reviewCertificateRenewal(workspaceID: UUID, expectedRevision: UUID,
        credentialID: String, certificateFile: Data) throws -> WorkspaceCertificateRenewalReview {
        try Task.checkCancellation()
        let renewed = try WorkspaceCertificateRenewalOverlay.readPublicFile(certificateFile)
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let context = try certificateRenewalContext(workspaceID: workspaceID, expectedRevision: expectedRevision,
                credentialID: credentialID, catalog: catalog)
            try WorkspaceCertificateRenewalOverlay.validatePolicy(renewed, replacing: context.current)
            let routes = try WorkspaceCertificateRenewalOverlay.validateUse(renewed, credentialID: credentialID,
                in: context.document, now: certificateRenewalNow())
            try Task.checkCancellation()
            return .init(id: UUID(), workspaceID: workspaceID, expectedRevision: expectedRevision,
                workspaceName: context.document.name, credentialID: credentialID,
                currentCertificate: context.current, renewedCertificate: renewed, affectedRouteIDs: routes,
                sourceWitness: context.witness, owner: certificateRenewalOwner,
                expires: ContinuousClock.now + .seconds(300))
        }
    }

    /// The caller retires this workspace's existing sessions before approval.
    /// Publication changes only its public local certificate and authorization
    /// revision, and requires a fresh Connect. A failed write reports no success
    /// even when the candidate can be read back; reload before another review.
    @discardableResult
    public func applyCertificateRenewal(_ review: WorkspaceCertificateRenewalReview,
                                       confirmedByUser: Bool) throws -> InstalledWorkspace {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        guard review.owner == certificateRenewalOwner else { throw WorkspaceStoreError.staleReview }
        guard ContinuousClock.now < review.expires else { throw WorkspaceCertificateRenewalError.expiredReview }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let context = try certificateRenewalContext(workspaceID: review.workspaceID,
                expectedRevision: review.expectedRevision, credentialID: review.credentialID, catalog: catalog)
            guard context.current == review.currentCertificate, context.witness == review.sourceWitness else {
                throw WorkspaceStoreError.staleReview
            }
            try WorkspaceCertificateRenewalOverlay.validatePolicy(review.renewedCertificate, replacing: context.current)
            let routes = try WorkspaceCertificateRenewalOverlay.validateUse(review.renewedCertificate,
                credentialID: review.credentialID, in: context.document, now: certificateRenewalNow())
            guard routes == review.affectedRouteIDs else { throw WorkspaceStoreError.staleReview }
            let saved = context.saved
            let renewal = WorkspaceCertificateRenewal(credentialID: review.credentialID,
                certificate: review.renewedCertificate.blob, sourceWitness: review.sourceWitness)
            let renewals = saved.certificateRenewals.filter { $0.credentialID != renewal.credentialID } + [renewal]
            guard renewals.count <= WorkspaceCertificateRenewalOverlay.limit,
                  renewals.reduce(0, { $0 + $1.certificate.count }) <= WorkspaceCertificateRenewalOverlay.maximumCertificateBytes else {
                throw FTError.limit("certificate.renewals")
            }
            let installed = InstalledWorkspace(id: saved.id, revision: UUID(), manifest: saved.manifest,
                envelopeDigest: saved.envelopeDigest, bindings: saved.bindings,
                inactiveSettings: saved.inactiveSettings, findings: saved.findings, connectLater: true,
                deviceKeys: saved.deviceKeys, deviceKeyAssignments: saved.deviceKeyAssignments,
                hostKeyPins: saved.hostKeyPins, certificateRenewals: renewals)
            _ = try installed.document()
            guard let index = catalog.workspaces.firstIndex(where: { $0.id == saved.id }) else {
                throw WorkspaceStoreError.staleReview
            }
            catalog.workspaces[index] = installed
            let next = try encode(catalog, limit: Self.catalogLimit)
            try Task.checkCancellation()
            guard ContinuousClock.now < review.expires else { throw WorkspaceCertificateRenewalError.expiredReview }
            _ = try WorkspaceCertificateRenewalOverlay.validateUse(review.renewedCertificate,
                credentialID: review.credentialID, in: context.document, now: certificateRenewalNow())
            try persistence.write(next, to: .catalog)
            return installed
        }
    }

    private func certificateRenewalContext(workspaceID: UUID, expectedRevision: UUID, credentialID: String,
        catalog: Catalog) throws -> (saved: InstalledWorkspace, document: WorkspaceDocument,
                                    current: SSHUserCertificate, witness: Data) {
        guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
              saved.revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
        let imported = try saved.importedDocument(), effective = try saved.document()
        guard imported.credentials.contains(where: { $0.id == credentialID && $0.userCertificate != nil }),
              let credential = effective.credentials.first(where: { $0.id == credentialID }),
              let current = credential.userCertificate else {
            throw WorkspaceCertificateRenewalError.unavailableCredential
        }
        guard !catalog.revokedFingerprints.contains(credential.fingerprint) else { throw WorkspaceStoreError.revokedIdentity }
        return (saved, effective, current,
                try WorkspaceCertificateRenewalOverlay.witness(credentialID: credentialID, in: imported))
    }

    /// Local revocation persists before any cleanup. It is not remote revocation.
    /// Transport integrations must also cancel signer grants and affected sessions.
    public func revokeLocally(fingerprint: String) throws {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            _ = try WorkspaceDocument.fingerprint(fingerprint)
            guard catalog.revokedFingerprints.count < 4096 || catalog.revokedFingerprints.contains(fingerprint)
            else { throw FTError.limit("store.revocations") }
            catalog.revokedFingerprints.insert(fingerprint)
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
        }
    }

    /// Device-wide denial survives relaunch and future imports. This reports
    /// actual protected-store state, including after an ambiguous write error;
    /// it does not certify that an earlier write reached durable storage.
    public func locallyRevokedCredentialFingerprints() throws -> Set<String> {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return catalog.revokedFingerprints
        }
    }

    public func availableCredentialIDs(workspaceID: UUID) throws -> Set<String> {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let workspace = catalog.workspaces.first(where: { $0.id == workspaceID }) else { throw FTError.stale }
            return try availableCredentials(workspace, catalog: catalog)
        }
    }

    private func availableCredentials(_ workspace: InstalledWorkspace, catalog: Catalog) throws -> Set<String> {
        let fingerprints = Set(try workspace.bindings.filter {
            if catalog.revokedFingerprints.contains($0.fingerprint) { return false }
            return try vault.fingerprint(account: $0.account) == $0.fingerprint
        }.map(\.fingerprint))
        return Set(try workspace.document().credentials.filter { fingerprints.contains($0.fingerprint) }.map(\.id))
    }

    /// A public reference can reuse a canonical identity already protected by
    /// this app, regardless of which workspace first supplied it. Metadata is
    /// checked under the same lease as review/installation; no key is exported,
    /// inserted, or granted permission to connect by this lookup.
    private func reusableCredentialAccounts(for document: WorkspaceDocument, preferredWorkspace: InstalledWorkspace?,
                                            catalog: Catalog) throws -> [CredentialIdentity: String] {
        let requested = Set(document.credentials.filter { !catalog.revokedFingerprints.contains($0.fingerprint) }
            .map(CredentialIdentity.init))
        var accounts: [CredentialIdentity: String] = [:]
        var checkedAccounts = Set<String>()
        // Keep existing live bindings stable even when a legacy catalog contains
        // more than one protected account for the same canonical identity.
        let candidates = preferredWorkspace.map { [$0] } ?? []
        for saved in candidates + catalog.workspaces.filter({ $0.id != preferredWorkspace?.id }) {
            let references = Dictionary(uniqueKeysWithValues: try saved.document().credentials.map { ($0.id, $0) })
            for binding in saved.bindings {
                guard let credential = references[binding.credentialID] else { throw WorkspaceStoreError.corruptStore }
                let identity = CredentialIdentity(credential)
                guard requested.contains(identity), accounts[identity] == nil,
                      checkedAccounts.insert(binding.account).inserted else { continue }
                guard try vault.fingerprint(account: binding.account) == identity.fingerprint else { continue }
                accounts[identity] = binding.account
            }
        }
        return accounts
    }

    private func credentialBindings(for document: WorkspaceDocument, accounts: [CredentialIdentity: String]) -> [InstalledWorkspace.Binding] {
        document.credentials.compactMap { credential in
            guard let account = accounts[CredentialIdentity(credential)] else { return nil }
            return .init(credentialID: credential.id, fingerprint: credential.fingerprint, account: account)
        }
    }

    /// Reconcile the complete accepted identity under the storage lease. Matching
    /// old workspace bytes alone cannot prove a migrated transfer-ID binding was
    /// published; the history and its durable journal must agree as well.
    public func recoverImport(exporterID: String, workspaceID: String, envelopeDigest: Data,
                              transferID: Data? = nil) throws -> WorkspaceImportReceipt? {
        try validateIdentity(envelopeDigest, transferID: transferID)
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let index = try catalog.workspaces.firstIndex(where: {
                let document = try $0.document()
                return document.exporterID == exporterID && document.id == workspaceID && $0.envelopeDigest == envelopeDigest
            }) else { return nil }
            var workspace = catalog.workspaces[index]
            let document = try workspace.document()
            guard catalog.acceptedImports.contains(where: {
                $0.exporterID == document.exporterID && $0.workspaceID == document.id && $0.bundleID == document.bundleID && $0.envelopeDigest == envelopeDigest
                    && (transferID == nil || $0.transferID == transferID)
            }) else { return nil }
            let available = try availableCredentials(workspace, catalog: catalog)
            // An exact reimport can fail before publishing its new offline
            // gate while older identical bytes are already accepted. Matching
            // history alone cannot turn that earlier connection approval into
            // a restored-but-online result. Reaffirm durability even after a
            // failed write made the gate visible before reporting its error.
            workspace.connectLater = true
            catalog.workspaces[index] = workspace
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
            return receipt(workspace, requested: document.credentials.map(\.id), available: available, cleanupPending: false)
        }
    }

    /// Preflight for a deliberate SSH host-key check. The destination never
    /// receives credentials; trusted jump hosts require their own sign-in. The
    /// caller must still acquire the process-wide network lease. Imported
    /// auto-connect settings cannot call this on the user's behalf.
    public func hostKeyVerificationDocument(workspaceID: UUID, expectedRevision: UUID, routeID: String,
                                           support: WorkspaceDocument.RouteSupport,
                                           replacing expectedPin: WorkspaceHostKeyPin? = nil) throws -> WorkspaceDocument {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return try hostKeyVerificationContext(workspaceID: workspaceID, expectedRevision: expectedRevision,
                routeID: routeID, support: support, catalog: catalog, replacing: expectedPin).document
        }
    }

    /// At most four explicit probes may own transit authentication, each for
    /// five minutes. A permit cannot authorize a normal destination login or
    /// survive an import, local trust/credential revocation, or explicit end.
    public func beginHostKeyVerification(workspaceID: UUID, expectedRevision: UUID, routeID: String,
        confirmedByUser: Bool, support: WorkspaceDocument.RouteSupport,
        replacing expectedPin: WorkspaceHostKeyPin? = nil) throws -> WorkspaceHostKeyProbe {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            _ = try hostKeyVerificationContext(workspaceID: workspaceID, expectedRevision: expectedRevision,
                routeID: routeID, support: support, catalog: catalog, replacing: expectedPin)
            let now = hostKeyProbeNow()
            hostKeyProbes = hostKeyProbes.filter { now < $0.value.expires }
            guard hostKeyProbes.count < 4 else { throw SSHAuthenticationError.busy }
            let probe = WorkspaceHostKeyProbe(id: UUID(), workspaceID: workspaceID,
                expectedRevision: expectedRevision, routeID: routeID, previousPin: expectedPin, owner: hostKeyPinOwner,
                expires: now + .seconds(300))
            hostKeyProbes[probe.id] = probe
            return probe
        }
    }

    public func endHostKeyVerification(_ probe: WorkspaceHostKeyProbe) {
        if probe.owner == hostKeyPinOwner, hostKeyProbes[probe.id] == probe { hostKeyProbes[probe.id] = nil }
    }

    public func validateHostKeyVerification(_ probe: WorkspaceHostKeyProbe,
        support: WorkspaceDocument.RouteSupport) throws -> WorkspaceDocument {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            return try validateHostKeyProbe(probe, support: support, catalog: catalog).document
        }
    }

    private func validateHostKeyProbe(_ probe: WorkspaceHostKeyProbe, support: WorkspaceDocument.RouteSupport,
        catalog: Catalog) throws -> HostKeyContext {
        guard probe.owner == hostKeyPinOwner, hostKeyProbes[probe.id] == probe,
              hostKeyProbeNow() < probe.expires else { throw SSHAuthenticationError.stale }
        return try hostKeyVerificationContext(workspaceID: probe.workspaceID,
            expectedRevision: probe.expectedRevision, routeID: probe.routeID, support: support, catalog: catalog,
            replacing: probe.previousPin)
    }

    /// The public key comes from the completed SSH key exchange. This review
    /// requires independent fingerprint confirmation; receiving a key over the
    /// same untrusted connection does not authenticate the server's identity.
    public func reviewHostKeyPin(workspaceID: UUID, expectedRevision: UUID, routeID: String,
                                 key: WorkspaceDocument.HostKey,
                                 support: WorkspaceDocument.RouteSupport,
                                 replacing expectedPin: WorkspaceHostKeyPin? = nil) throws -> WorkspaceHostKeyPinReview {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let context = try hostKeyVerificationContext(workspaceID: workspaceID, expectedRevision: expectedRevision,
                routeID: routeID, support: support, catalog: catalog, replacing: expectedPin)
            let pin = WorkspaceHostKeyPin(trustID: context.route.trustID, key: key,
                sourceWitness: try WorkspaceHostKeyOverlay.witness(trustID: context.route.trustID,
                    in: context.saved.importedDocument()))
            try validateHostKeyPin(pin, context: context, catalog: catalog, support: support)
            if expectedPin?.key == key { throw WorkspaceHostKeyPinError.unchangedKey }
            return .init(id: UUID(), workspaceID: workspaceID, expectedRevision: expectedRevision,
                workspaceName: context.document.name, routeID: routeID, trustID: pin.trustID,
                host: context.route.host, port: context.route.port, key: key, previousPin: expectedPin,
                sourceWitness: pin.sourceWitness, owner: hostKeyPinOwner)
        }
    }

    /// Publish only the reviewed first-use pin or exact prior phone-pin
    /// replacement. Imported trust never changes. Existing sessions must be
    /// retired by the caller before changing this revision.
    /// New connections need a fresh deliberate Connect; no key is read here.
    @discardableResult
    public func acceptHostKeyPin(_ review: WorkspaceHostKeyPinReview, confirmedByUser: Bool,
                                 support: WorkspaceDocument.RouteSupport) throws -> InstalledWorkspace {
        guard confirmedByUser else { throw WorkspaceStoreError.reviewRequired }
        guard review.owner == hostKeyPinOwner else { throw WorkspaceStoreError.staleReview }
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let context = try hostKeyVerificationContext(workspaceID: review.workspaceID,
                expectedRevision: review.expectedRevision, routeID: review.routeID, support: support, catalog: catalog,
                replacing: review.previousPin)
            let saved = context.saved
            guard context.route.trustID == review.trustID, context.route.host == review.host,
                  context.route.port == review.port,
                  review.sourceWitness == (try WorkspaceHostKeyOverlay.witness(trustID: review.trustID,
                    in: saved.importedDocument())) else { throw WorkspaceStoreError.staleReview }
            let pin = WorkspaceHostKeyPin(trustID: review.trustID, key: review.key, sourceWitness: review.sourceWitness)
            try validateHostKeyPin(pin, context: context, catalog: catalog, support: support)
            let pins = saved.hostKeyPins.filter { $0.trustID != pin.trustID } + [pin]
            let installed = InstalledWorkspace(id: saved.id, revision: UUID(), manifest: saved.manifest,
                envelopeDigest: saved.envelopeDigest, bindings: saved.bindings,
                inactiveSettings: saved.inactiveSettings, findings: saved.findings, connectLater: true,
                deviceKeys: saved.deviceKeys, deviceKeyAssignments: saved.deviceKeyAssignments, hostKeyPins: pins,
                certificateRenewals: saved.certificateRenewals)
            _ = try installed.document()
            guard let index = catalog.workspaces.firstIndex(where: { $0.id == saved.id }) else {
                throw WorkspaceStoreError.staleReview
            }
            catalog.workspaces[index] = installed
            let next = try encode(catalog, limit: Self.catalogLimit)
            try Task.checkCancellation()
            try persistence.write(next, to: .catalog)
            return installed
        }
    }

    private typealias HostKeyContext = (saved: InstalledWorkspace, document: WorkspaceDocument,
                                       route: WorkspaceDocument.Route)

    private func hostKeyVerificationContext(workspaceID: UUID, expectedRevision: UUID, routeID: String,
        support: WorkspaceDocument.RouteSupport, catalog: Catalog,
        replacing expectedPin: WorkspaceHostKeyPin? = nil) throws -> HostKeyContext {
        guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
              saved.revision == expectedRevision else { throw WorkspaceStoreError.staleReview }
        let document = try saved.document()
        guard let route = document.routes.first(where: { $0.id == routeID }),
              let trust = document.hostTrust.first(where: { $0.id == route.trustID }) else {
            throw WorkspaceStoreError.staleReview
        }
        guard route.mode == "direct_ssh" || route.mode == "frankenterm_mux" else {
            throw WorkspaceHostKeyPinError.unsupportedRoute
        }
        if let expectedPin {
            let imported = try saved.importedDocument()
            guard imported.hostTrust.first(where: { $0.id == trust.id })?.hasConfiguredIdentity == false else {
                throw WorkspaceHostKeyPinError.alreadyConfigured
            }
            guard try saved.phoneHostKeyPin(forRouteID: routeID) == expectedPin else {
                throw WorkspaceStoreError.staleReview
            }
        } else {
            guard !trust.hasConfiguredIdentity else { throw WorkspaceHostKeyPinError.alreadyConfigured }
        }
        let hops = try document.orderedJumpRoutes(forRouteID: routeID)
        guard hops.count <= support.maximumJumpHops else { throw WorkspaceHostKeyPinError.unsupportedRoute }
        // A direct key exchange never reads protected-key metadata. For a
        // tunneled check, every transit route must independently be ready.
        let available = hops.isEmpty ? [] : try availableCredentials(saved, catalog: catalog)
        let states = try readiness(document: document, workspaceID: workspaceID, available: available,
            findings: saved.findings, catalog: catalog, support: support)
        guard let state = states.first(where: { $0.routeID == routeID }),
              !state.issues.contains(.unsupportedRequirement), !state.issues.contains(.transportUnavailable),
              !state.issues.contains(.transportAlgorithmUnavailable) else {
            throw WorkspaceHostKeyPinError.unsupportedPolicy
        }
        for hop in hops {
            let transit = try document.readiness(forRouteID: hop.id, availableCredentialIDs: available,
                reviewedTrustIDs: Set(document.hostTrust.map(\.id)), revokedCredentialFingerprints: catalog.revokedFingerprints,
                support: support, revokedHostKeysByTrustScope: hostRevocations(workspaceID, document: document, catalog: catalog),
                requiredHostCapabilitiesByTrustScope: hostRequirements(workspaceID, catalog: catalog),
                hostAlgorithmPoliciesByTrustScope: hostAlgorithmPolicies(workspaceID, catalog: catalog),
                hostRevocationSourcesByTrustScope: hostRevocationSources(workspaceID, catalog: catalog),
                transitForRouteID: routeID)
            guard transit.isLocallyReady,
                  states.first(where: { $0.routeID == hop.id })?.issues.contains(.unsupportedRequirement) != true else {
                throw WorkspaceHostKeyPinError.jumpNotReady
            }
        }
        return (saved, document, route)
    }

    /// This exception applies only to the final destination's absent or
    /// explicitly replaced phone pin and credentials. Every transit peer still
    /// uses ordinary pinned host policy, credential selection and live
    /// authorization. A destination login cannot
    /// carry a probe permit, even if that destination later becomes ready.
    private func validateHostKeyProbeTransit(_ probe: WorkspaceHostKeyProbe?, workspaceID: UUID,
        revision: UUID, routeID: String, destinationID: String?, support: WorkspaceDocument.RouteSupport,
        catalog: Catalog) throws -> Bool {
        guard let probe else { return false }
        guard probe.workspaceID == workspaceID, probe.expectedRevision == revision,
              let destinationID, probe.routeID == destinationID, routeID != destinationID else {
            throw SSHAuthenticationError.denied
        }
        let context = try validateHostKeyProbe(probe, support: support, catalog: catalog)
        guard try context.document.orderedJumpRoutes(forRouteID: destinationID).contains(where: { $0.id == routeID }) else {
            throw SSHAuthenticationError.denied
        }
        return true
    }

    private func validateHostKeyPin(_ pin: WorkspaceHostKeyPin, context: HostKeyContext, catalog: Catalog,
                                    support: WorkspaceDocument.RouteSupport) throws {
        let pins = context.saved.hostKeyPins.filter { $0.trustID != pin.trustID } + [pin]
        let candidate = try WorkspaceHostKeyOverlay.document(effective: context.document,
            imported: context.saved.importedDocument(), pins: pins)
        // This is a reviewed configuration change, not a live authorization.
        // Require an eligible key family without fabricating KEX evidence; the
        // next actual handshake must supply its negotiated signature separately.
        guard candidate.hostTrust.first(where: { $0.id == context.route.trustID })?.pins.contains(pin.key) == true else {
            throw WorkspaceHostKeyPinError.unsupportedPolicy
        }
        let state = try candidate.readiness(forRouteID: context.route.id, availableCredentialIDs: [],
            reviewedTrustIDs: Set(candidate.hostTrust.map(\.id)), support: support,
            revokedHostKeysByTrustScope: hostRevocations(context.saved.id, document: candidate, catalog: catalog),
            requiredHostCapabilitiesByTrustScope: hostRequirements(context.saved.id, catalog: catalog),
            hostAlgorithmPoliciesByTrustScope: hostAlgorithmPolicies(context.saved.id, catalog: catalog),
            hostRevocationSourcesByTrustScope: hostRevocationSources(context.saved.id, catalog: catalog))
        if state.issues.contains(.hostIdentityRevoked) || state.issues.contains(.locallyRejectedTrust) {
            throw WorkspaceHostKeyPinError.revoked
        }
        guard !state.issues.contains(.hostTrustMissing), !state.issues.contains(.hostAlgorithmUnavailable),
              !state.issues.contains(.transportAlgorithmUnavailable), !state.issues.contains(.unsupportedRequirement) else {
            throw WorkspaceHostKeyPinError.unsupportedPolicy
        }
    }

    /// Durable local denial is independent of incoming pins and bundle freshness.
    /// Future transport owners must also retire attempts using this trust scope.
    public func revokeHostLocally(workspaceID: UUID, trustID: String, key: WorkspaceDocument.HostKey) throws {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let workspace = catalog.workspaces.first(where: { $0.id == workspaceID }),
                  let trust = try workspace.document().hostTrust.first(where: { $0.id == trustID }) else { throw FTError.stale }
            let endpoint = HostRevocation(host: trust.host, port: trust.port, key: key)
            let scoped = ScopedHostRevocation(workspaceID: workspaceID, scope: trust.canonicalTrustScope, key: key)
            catalog.hostRevocations.insert(endpoint)
            catalog.scopedHostRevocations.insert(scoped)
            guard catalog.hostRevocations.count <= Self.hostRevocationLimit,
                  catalog.scopedHostRevocations.count <= Self.scopedHostRevocationLimit else { throw FTError.limit("store.host_revocations") }
            processHostRevocations.insert(endpoint)
            processScopedHostRevocations.insert(scoped)
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
        }
    }

    /// Imported positive pins cannot erase an endpoint-wide local rejection.
    public func revokeHostKeyLocally(host: String, port: UInt16, algorithm: String, fingerprint: String) throws {
        let entry = HostRevocation(host: try WorkspaceDocument.host(host), port: try WorkspaceDocument.port(UInt64(port)),
                                  key: try WorkspaceDocument.HostKey(algorithm: algorithm, fingerprint: fingerprint))
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard catalog.hostRevocations.count < Self.hostRevocationLimit || catalog.hostRevocations.contains(entry) else {
                throw FTError.limit("store.host_revocations")
            }
            catalog.hostRevocations.insert(entry)
            processHostRevocations.insert(entry)
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
        }
    }

    /// A transport must consult durable local policy before using imported trust.
    /// It still owns cryptographic certificate/signature checks and qualification
    /// of its supported algorithms and capabilities.
    public func verifyHostKey(workspaceID: UUID, routeID: String, presented: WorkspaceDocument.HostKey,
                              certificateAuthority: WorkspaceDocument.HostKey? = nil,
                              hostCertificate: SSHHostCertificate? = nil,
                              rawHostIdentity: SSHPublicIdentity? = nil,
                              negotiatedHostSignature: String? = nil,
                              negotiatedTransport: SSHTransportAlgorithms? = nil,
                              support: WorkspaceDocument.RouteSupport = .offlineOnly) throws -> WorkspaceDocument.HostVerificationDecision {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }) else { throw FTError.stale }
            let document = try saved.document()
            guard let route = document.routes.first(where: { $0.id == routeID }),
                  let trust = document.hostTrust.first(where: { $0.id == route.trustID }) else { throw FTError.stale }
            let rejected = hostRevocations(workspaceID, document: document, catalog: catalog)
            let fingerprints = Set((rejected[trust.canonicalTrustScope] ?? []).map(\.fingerprint))
            if fingerprints.contains(presented.fingerprint) || certificateAuthority.map({ fingerprints.contains($0.fingerprint) }) == true {
                return .revoked
            }
            if let certificate = hostCertificate,
               [certificate.fingerprint, certificate.subject.fingerprint, certificate.authority.fingerprint].contains(where: fingerprints.contains) {
                return .revoked
            }
            let imported = try saved.importedDocument()
            var blocked = WorkspacePortabilityPolicy.blockedRouteIDs(in: imported,
                requiredEntityIDs: Set(saved.findings.filter { $0.disposition == 1 }.map(\.entityID)))
            let reviewRequired = try WorkspaceDeviceKeyOverlay.reviewRequiredRouteIDs(imported: imported,
                assignments: saved.deviceKeyAssignments)
            blocked.formUnion(WorkspacePortabilityPolicy.blockedRouteIDs(in: document,
                requiredEntityIDs: reviewRequired.intersection(Set(document.routes.map(\.id)))))
            if blocked.contains(routeID) { return .unsupportedPolicy }
            return try document.verifyHostKey(forRouteID: routeID, presented: presented,
                certificateAuthority: certificateAuthority, hostCertificate: hostCertificate,
                rawHostIdentity: rawHostIdentity,
                negotiatedHostSignature: negotiatedHostSignature,
                negotiatedTransport: negotiatedTransport,
                reviewedTrustIDs: Set(document.hostTrust.map(\.id)),
                support: support, revokedHostKeysByTrustScope: rejected,
                requiredHostCapabilitiesByTrustScope: hostRequirements(workspaceID, catalog: catalog),
                hostAlgorithmPoliciesByTrustScope: hostAlgorithmPolicies(workspaceID, catalog: catalog),
                hostRevocationSourcesByTrustScope: hostRevocationSources(workspaceID, catalog: catalog))
        }
    }

    /// Issue no private material and perform no interactive Keychain read here.
    /// The bounded signing worker uses this snapshot outside the persistence
    /// lease, then revalidates it before exposing its result to the transport.
    public func authorizeSSHAuthentication(workspaceID: UUID, expectedRevision: UUID,
        routeID: String, credentialID: String, presentedHostKey: WorkspaceDocument.HostKey,
        hostCertificate: SSHHostCertificate? = nil,
        rawHostIdentity: SSHPublicIdentity? = nil,
        negotiatedHostSignature: String? = nil,
        negotiatedTransport: SSHTransportAlgorithms? = nil,
        support: WorkspaceDocument.RouteSupport, transitForRouteID: String? = nil,
        hostKeyProbe: WorkspaceHostKeyProbe? = nil) throws -> WorkspaceSSHAuthorization {
        try authorizeSSHAuthentication(workspaceID: workspaceID, expectedRevision: expectedRevision,
            routeID: routeID, credentialID: credentialID, presentedHostKey: presentedHostKey,
            hostCertificate: hostCertificate, rawHostIdentity: rawHostIdentity, negotiatedHostSignature: negotiatedHostSignature,
            negotiatedTransport: negotiatedTransport,
            support: support, transitForRouteID: transitForRouteID,
            hostKeyProbe: hostKeyProbe, forAuthentication: true)
    }

    private func authorizeSSHAuthentication(workspaceID: UUID, expectedRevision: UUID,
        routeID: String, credentialID: String, presentedHostKey: WorkspaceDocument.HostKey,
        hostCertificate: SSHHostCertificate?,
        rawHostIdentity: SSHPublicIdentity?,
        negotiatedHostSignature: String?,
        negotiatedTransport: SSHTransportAlgorithms?,
        support: WorkspaceDocument.RouteSupport, transitForRouteID: String?,
        hostKeyProbe: WorkspaceHostKeyProbe?, forAuthentication: Bool) throws -> WorkspaceSSHAuthorization {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
                  saved.revision == expectedRevision else { throw SSHAuthenticationError.stale }
            let document = try saved.document()
            guard let route = document.routes.first(where: { $0.id == routeID }),
                  transitForRouteID != nil || route.mode == "direct_ssh" || route.mode == "frankenterm_mux",
                  route.authenticationMethods.contains(.publicKey), route.credentialIDs.contains(credentialID),
                  let credential = document.credentials.first(where: { $0.id == credentialID }),
                  let binding = saved.bindings.first(where: { $0.credentialID == credentialID }),
                  binding.fingerprint == credential.fingerprint,
                  !catalog.revokedFingerprints.contains(credential.fingerprint) else { throw SSHAuthenticationError.denied }
            let available = try availableCredentials(saved, catalog: catalog)
            let certificateTime: Date? = forAuthentication ? Date() : nil
            let states = try readiness(document: document, workspaceID: workspaceID,
                available: available, findings: saved.findings,
                catalog: catalog, support: support, certificateTime: certificateTime)
            let probeTransit = try validateHostKeyProbeTransit(hostKeyProbe, workspaceID: workspaceID,
                revision: expectedRevision, routeID: routeID, destinationID: transitForRouteID,
                support: support, catalog: catalog)
            let selected: WorkspaceDocument.RouteReadiness
            if let destinationID = transitForRouteID {
                let chain = try document.orderedJumpRoutes(forRouteID: destinationID)
                guard !chain.isEmpty, chain.count <= support.maximumJumpHops,
                      chain.contains(where: { $0.id == routeID }),
                      probeTransit || states.first(where: { $0.routeID == destinationID })?.isLocallyReady == true else {
                    throw SSHAuthenticationError.denied
                }
                selected = try document.readiness(forRouteID: routeID, availableCredentialIDs: available,
                    reviewedTrustIDs: Set(document.hostTrust.map(\.id)), revokedCredentialFingerprints: catalog.revokedFingerprints,
                    support: support, revokedHostKeysByTrustScope: hostRevocations(workspaceID, document: document, catalog: catalog),
                    requiredHostCapabilitiesByTrustScope: hostRequirements(workspaceID, catalog: catalog),
                    hostAlgorithmPoliciesByTrustScope: hostAlgorithmPolicies(workspaceID, catalog: catalog),
                    hostRevocationSourcesByTrustScope: hostRevocationSources(workspaceID, catalog: catalog),
                    transitForRouteID: destinationID, certificateTime: certificateTime)
            } else {
                guard let state = states.first(where: { $0.routeID == routeID }) else { throw SSHAuthenticationError.denied }
                selected = state
            }
            guard selected.isLocallyReady, selected.usableCredentialIDs.contains(credentialID) else { throw SSHAuthenticationError.denied }
            try requireSSHHostTrust(saved: saved, document: document, route: route,
                presentedHostKey: presentedHostKey, hostCertificate: hostCertificate,
                rawHostIdentity: rawHostIdentity,
                negotiatedHostSignature: negotiatedHostSignature, negotiatedTransport: negotiatedTransport,
                support: support, catalog: catalog,
                transitForRouteID: transitForRouteID, certificateTime: certificateTime)
            return .init(storeOwner: sshAuthorizationOwner, account: binding.account,
                workspaceID: workspaceID, workspaceRevision: saved.revision, routeID: routeID,
                credentialID: credentialID, host: route.host, port: route.port, user: route.user,
                routeMode: route.mode, jumpRouteIDs: route.jumpRoutes,
                transitForRouteID: transitForRouteID, hostKeyProbe: hostKeyProbe,
                algorithm: credential.algorithm, fingerprint: credential.fingerprint, presentedHostKey: presentedHostKey,
                userCertificate: credential.userCertificate, publicKeyAlgorithmPolicy: route.publicKeyAlgorithmPolicy,
                hostCertificate: hostCertificate, rawHostIdentity: rawHostIdentity,
                negotiatedHostSignature: negotiatedHostSignature, negotiatedTransport: negotiatedTransport)
        }
    }

    /// A revision match alone is insufficient: local identity/host revocations
    /// can change without replacing the workspace. Repeat the complete policy
    /// and protected metadata checks under the same catalog lease.
    public func validateSSHAuthentication(_ authorization: WorkspaceSSHAuthorization,
        support: WorkspaceDocument.RouteSupport) throws {
        guard authorization.storeOwner == sshAuthorizationOwner else { throw SSHAuthenticationError.stale }
        let current = try authorizeSSHAuthentication(workspaceID: authorization.workspaceID,
            expectedRevision: authorization.workspaceRevision, routeID: authorization.routeID,
            credentialID: authorization.credentialID, presentedHostKey: authorization.presentedHostKey,
            hostCertificate: authorization.hostCertificate, rawHostIdentity: authorization.rawHostIdentity,
            negotiatedHostSignature: authorization.negotiatedHostSignature,
            negotiatedTransport: authorization.negotiatedTransport,
            support: support,
            transitForRouteID: authorization.transitForRouteID, hostKeyProbe: authorization.hostKeyProbe, forAuthentication: false)
        guard current == authorization else { throw SSHAuthenticationError.stale }
    }

    /// Password authentication has no imported private-key binding. It still
    /// requires the complete durable route graph, mandatory policy and actual
    /// peer pin under the same persistence lease as public-key authorization.
    public func authorizeSSHPasswordAuthentication(workspaceID: UUID, expectedRevision: UUID,
        routeID: String, presentedHostKey: WorkspaceDocument.HostKey,
        hostCertificate: SSHHostCertificate? = nil,
        rawHostIdentity: SSHPublicIdentity? = nil,
        negotiatedHostSignature: String? = nil,
        negotiatedTransport: SSHTransportAlgorithms? = nil,
        support: WorkspaceDocument.RouteSupport, transitForRouteID: String? = nil,
        hostKeyProbe: WorkspaceHostKeyProbe? = nil) throws -> WorkspaceSSHPasswordAuthorization {
        try authorizeSSHPasswordAuthentication(workspaceID: workspaceID, expectedRevision: expectedRevision,
            routeID: routeID, presentedHostKey: presentedHostKey, hostCertificate: hostCertificate,
            rawHostIdentity: rawHostIdentity,
            negotiatedHostSignature: negotiatedHostSignature, negotiatedTransport: negotiatedTransport, support: support,
            transitForRouteID: transitForRouteID, hostKeyProbe: hostKeyProbe, forAuthentication: true)
    }

    private func authorizeSSHPasswordAuthentication(workspaceID: UUID, expectedRevision: UUID,
        routeID: String, presentedHostKey: WorkspaceDocument.HostKey,
        hostCertificate: SSHHostCertificate?,
        rawHostIdentity: SSHPublicIdentity?,
        negotiatedHostSignature: String?,
        negotiatedTransport: SSHTransportAlgorithms?,
        support: WorkspaceDocument.RouteSupport, transitForRouteID: String?,
        hostKeyProbe: WorkspaceHostKeyProbe?, forAuthentication: Bool) throws -> WorkspaceSSHPasswordAuthorization {
        let selected = try authorizeSSHAccountAuthentication(method: .password, workspaceID: workspaceID,
            expectedRevision: expectedRevision, routeID: routeID, presentedHostKey: presentedHostKey,
            hostCertificate: hostCertificate, rawHostIdentity: rawHostIdentity, negotiatedHostSignature: negotiatedHostSignature,
            negotiatedTransport: negotiatedTransport,
            support: support, transitForRouteID: transitForRouteID,
            hostKeyProbe: hostKeyProbe, forAuthentication: forAuthentication)
        return .init(storeOwner: sshAuthorizationOwner, workspaceID: workspaceID, workspaceRevision: selected.revision,
            routeID: routeID, host: selected.route.host, port: selected.route.port, user: selected.route.user,
            routeMode: selected.route.mode, jumpRouteIDs: selected.route.jumpRoutes,
            transitForRouteID: transitForRouteID, hostKeyProbe: hostKeyProbe, presentedHostKey: presentedHostKey,
            hostCertificate: hostCertificate, rawHostIdentity: rawHostIdentity, negotiatedHostSignature: negotiatedHostSignature,
            negotiatedTransport: negotiatedTransport)
    }

    /// Keyboard-interactive has its own imported method authorization. Permission
    /// to send a password never grants permission to answer this method's prompts.
    public func authorizeSSHKeyboardInteractiveAuthentication(workspaceID: UUID, expectedRevision: UUID,
        routeID: String, presentedHostKey: WorkspaceDocument.HostKey,
        hostCertificate: SSHHostCertificate? = nil,
        rawHostIdentity: SSHPublicIdentity? = nil,
        negotiatedHostSignature: String? = nil,
        negotiatedTransport: SSHTransportAlgorithms? = nil,
        support: WorkspaceDocument.RouteSupport, transitForRouteID: String? = nil,
        hostKeyProbe: WorkspaceHostKeyProbe? = nil) throws -> WorkspaceSSHKeyboardInteractiveAuthorization {
        try authorizeSSHKeyboardInteractiveAuthentication(workspaceID: workspaceID, expectedRevision: expectedRevision,
            routeID: routeID, presentedHostKey: presentedHostKey, hostCertificate: hostCertificate,
            rawHostIdentity: rawHostIdentity,
            negotiatedHostSignature: negotiatedHostSignature, negotiatedTransport: negotiatedTransport, support: support,
            transitForRouteID: transitForRouteID, hostKeyProbe: hostKeyProbe, forAuthentication: true)
    }

    private func authorizeSSHKeyboardInteractiveAuthentication(workspaceID: UUID, expectedRevision: UUID,
        routeID: String, presentedHostKey: WorkspaceDocument.HostKey,
        hostCertificate: SSHHostCertificate?,
        rawHostIdentity: SSHPublicIdentity?,
        negotiatedHostSignature: String?,
        negotiatedTransport: SSHTransportAlgorithms?,
        support: WorkspaceDocument.RouteSupport, transitForRouteID: String?,
        hostKeyProbe: WorkspaceHostKeyProbe?, forAuthentication: Bool) throws -> WorkspaceSSHKeyboardInteractiveAuthorization {
        let selected = try authorizeSSHAccountAuthentication(method: .keyboardInteractive, workspaceID: workspaceID,
            expectedRevision: expectedRevision, routeID: routeID, presentedHostKey: presentedHostKey,
            hostCertificate: hostCertificate, rawHostIdentity: rawHostIdentity, negotiatedHostSignature: negotiatedHostSignature,
            negotiatedTransport: negotiatedTransport,
            support: support, transitForRouteID: transitForRouteID,
            hostKeyProbe: hostKeyProbe, forAuthentication: forAuthentication)
        return .init(storeOwner: sshAuthorizationOwner, workspaceID: workspaceID, workspaceRevision: selected.revision,
            routeID: routeID, host: selected.route.host, port: selected.route.port, user: selected.route.user,
            routeMode: selected.route.mode, jumpRouteIDs: selected.route.jumpRoutes,
            transitForRouteID: transitForRouteID, hostKeyProbe: hostKeyProbe, presentedHostKey: presentedHostKey,
            hostCertificate: hostCertificate, rawHostIdentity: rawHostIdentity, negotiatedHostSignature: negotiatedHostSignature,
            negotiatedTransport: negotiatedTransport)
    }

    private func authorizeSSHAccountAuthentication(method: WorkspaceDocument.AuthenticationMethod,
        workspaceID: UUID, expectedRevision: UUID, routeID: String, presentedHostKey: WorkspaceDocument.HostKey,
        hostCertificate: SSHHostCertificate?,
        rawHostIdentity: SSHPublicIdentity?,
        negotiatedHostSignature: String?,
        negotiatedTransport: SSHTransportAlgorithms?,
        support: WorkspaceDocument.RouteSupport, transitForRouteID: String?,
        hostKeyProbe: WorkspaceHostKeyProbe?, forAuthentication: Bool) throws -> (route: WorkspaceDocument.Route, revision: UUID) {
        guard method == .password || method == .keyboardInteractive else { throw SSHAuthenticationError.denied }
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
                  saved.revision == expectedRevision else { throw SSHAuthenticationError.stale }
            let document = try saved.document()
            guard let route = document.routes.first(where: { $0.id == routeID }),
                  transitForRouteID != nil || route.mode == "direct_ssh" || route.mode == "frankenterm_mux",
                  route.authenticationMethods.contains(method), support.authenticationMethods.contains(method) else {
                throw SSHAuthenticationError.denied
            }
            let available = try availableCredentials(saved, catalog: catalog)
            let certificateTime: Date? = forAuthentication ? Date() : nil
            let states = try readiness(document: document, workspaceID: workspaceID,
                available: available, findings: saved.findings, catalog: catalog, support: support, certificateTime: certificateTime)
            let probeTransit = try validateHostKeyProbeTransit(hostKeyProbe, workspaceID: workspaceID,
                revision: expectedRevision, routeID: routeID, destinationID: transitForRouteID,
                support: support, catalog: catalog)
            let selected: WorkspaceDocument.RouteReadiness
            if let destinationID = transitForRouteID {
                let chain = try document.orderedJumpRoutes(forRouteID: destinationID)
                guard !chain.isEmpty, chain.count <= support.maximumJumpHops,
                      chain.contains(where: { $0.id == routeID }),
                      probeTransit || states.first(where: { $0.routeID == destinationID })?.isLocallyReady == true else {
                    throw SSHAuthenticationError.denied
                }
                selected = try document.readiness(forRouteID: routeID, availableCredentialIDs: available,
                    reviewedTrustIDs: Set(document.hostTrust.map(\.id)), revokedCredentialFingerprints: catalog.revokedFingerprints,
                    support: support, revokedHostKeysByTrustScope: hostRevocations(workspaceID, document: document, catalog: catalog),
                    requiredHostCapabilitiesByTrustScope: hostRequirements(workspaceID, catalog: catalog),
                    hostAlgorithmPoliciesByTrustScope: hostAlgorithmPolicies(workspaceID, catalog: catalog),
                    hostRevocationSourcesByTrustScope: hostRevocationSources(workspaceID, catalog: catalog),
                    transitForRouteID: destinationID, certificateTime: certificateTime)
            } else {
                guard let state = states.first(where: { $0.routeID == routeID }) else { throw SSHAuthenticationError.denied }
                selected = state
            }
            guard selected.isLocallyReady else { throw SSHAuthenticationError.denied }
            try requireSSHHostTrust(saved: saved, document: document, route: route,
                presentedHostKey: presentedHostKey, hostCertificate: hostCertificate,
                rawHostIdentity: rawHostIdentity,
                negotiatedHostSignature: negotiatedHostSignature, negotiatedTransport: negotiatedTransport,
                support: support, catalog: catalog,
                transitForRouteID: transitForRouteID, certificateTime: certificateTime)
            return (route, saved.revision)
        }
    }

    /// Classify the actual handshake key and capture usable expected pins under
    /// the caller's existing catalog lease. A later read could describe a
    /// different revision or miss a revocation, so no second snapshot is used.
    private func requireSSHHostTrust(saved: InstalledWorkspace, document: WorkspaceDocument,
        route: WorkspaceDocument.Route, presentedHostKey: WorkspaceDocument.HostKey,
        hostCertificate: SSHHostCertificate?, rawHostIdentity: SSHPublicIdentity?,
        negotiatedHostSignature: String?, negotiatedTransport: SSHTransportAlgorithms?, support: WorkspaceDocument.RouteSupport,
        catalog: Catalog, transitForRouteID: String?, certificateTime: Date?) throws {
        let reviewed = Set(document.hostTrust.map(\.id))
        let revoked = hostRevocations(saved.id, document: document, catalog: catalog)
        let required = hostRequirements(saved.id, catalog: catalog)
        let decision = try document.verifyHostKey(forRouteID: route.id, presented: presentedHostKey,
            hostCertificate: hostCertificate, rawHostIdentity: rawHostIdentity, negotiatedHostSignature: negotiatedHostSignature,
            negotiatedTransport: negotiatedTransport,
            reviewedTrustIDs: reviewed, support: support, revokedHostKeysByTrustScope: revoked,
            requiredHostCapabilitiesByTrustScope: required,
            hostAlgorithmPoliciesByTrustScope: hostAlgorithmPolicies(saved.id, catalog: catalog),
            hostRevocationSourcesByTrustScope: hostRevocationSources(saved.id, catalog: catalog), certificateTime: certificateTime)
        if decision == .pinMismatch {
            guard let trust = document.hostTrust.first(where: { $0.id == route.trustID }) else {
                throw SSHAuthenticationError.denied
            }
            let denied = Set((revoked[trust.canonicalTrustScope] ?? []).map(\.fingerprint))
                .union(document.hostTrust.filter { $0.canonicalTrustScope == trust.canonicalTrustScope }
                    .flatMap(\.revokedKeys).map(\.fingerprint))
            let algorithms = try document.hostAlgorithmPolicy(forTrustID: trust.id,
                additional: hostAlgorithmPolicies(saved.id, catalog: catalog))
            let sourcePolicy = try document.hostRevocationPolicy(forTrustID: trust.id,
                additional: hostRevocationSources(saved.id, catalog: catalog))
            // Expected identities are review metadata, not another handshake.
            // Filter their qualified families without inventing a signature.
            let expected = trust.pins.filter {
                !denied.contains($0.fingerprint) && support.hostKeyAlgorithms.contains($0.algorithm)
                    && algorithms.permitsHostKeyFamily($0.algorithm, qualifiedSignatures: support.hostSignatureAlgorithms)
                    && !sourcePolicy.denies(presented: $0, rawIdentity: nil, certificate: nil)
            }
            let certificateSupported = support.capabilities.contains(WorkspaceDocument.hostCertificateCapability)
                && support.hostKeyAlgorithms.intersection(SSHHostCertificate.supportedAlgorithms).contains(where: {
                    algorithms.permitsHostKeyFamily($0, qualifiedSignatures: support.hostSignatureAlgorithms)
                })
            let authorities = trust.certificateAuthorities.filter {
                certificateSupported && !denied.contains($0.fingerprint)
                    && SSHHostCertificate.supportedAuthorityAlgorithms.contains($0.algorithm)
                    && algorithms.permitsCertificateAuthorityFamily($0.algorithm)
                    && !sourcePolicy.denies(presented: $0, rawIdentity: nil, certificate: nil)
            }
            // Missing or unusable trust is a policy refusal, not a changed-key
            // review. The preceding readiness check normally rules this out.
            guard !expected.isEmpty || !authorities.isEmpty else { throw SSHAuthenticationError.denied }
            throw WorkspaceSSHHostKeyMismatch(workspaceID: saved.id, expectedRevision: saved.revision,
                route: route, transitForRouteID: transitForRouteID, expectedKeys: expected,
                presentedKey: presentedHostKey, expectedCertificateAuthorities: authorities,
                hostCertificate: hostCertificate)
        }
        guard decision.isTrusted else { throw SSHAuthenticationError.denied }
    }

    public func validateSSHPasswordAuthentication(_ authorization: WorkspaceSSHPasswordAuthorization,
        support: WorkspaceDocument.RouteSupport) throws {
        guard authorization.storeOwner == sshAuthorizationOwner else { throw SSHAuthenticationError.stale }
        let current = try authorizeSSHPasswordAuthentication(workspaceID: authorization.workspaceID,
            expectedRevision: authorization.workspaceRevision, routeID: authorization.routeID,
            presentedHostKey: authorization.presentedHostKey, hostCertificate: authorization.hostCertificate,
            rawHostIdentity: authorization.rawHostIdentity,
            negotiatedHostSignature: authorization.negotiatedHostSignature,
            negotiatedTransport: authorization.negotiatedTransport, support: support,
            transitForRouteID: authorization.transitForRouteID, hostKeyProbe: authorization.hostKeyProbe, forAuthentication: false)
        guard current == authorization else { throw SSHAuthenticationError.stale }
    }

    public func validateSSHKeyboardInteractiveAuthentication(_ authorization: WorkspaceSSHKeyboardInteractiveAuthorization,
        support: WorkspaceDocument.RouteSupport) throws {
        guard authorization.storeOwner == sshAuthorizationOwner else { throw SSHAuthenticationError.stale }
        let current = try authorizeSSHKeyboardInteractiveAuthentication(workspaceID: authorization.workspaceID,
            expectedRevision: authorization.workspaceRevision, routeID: authorization.routeID,
            presentedHostKey: authorization.presentedHostKey, hostCertificate: authorization.hostCertificate,
            rawHostIdentity: authorization.rawHostIdentity,
            negotiatedHostSignature: authorization.negotiatedHostSignature,
            negotiatedTransport: authorization.negotiatedTransport, support: support,
            transitForRouteID: authorization.transitForRouteID, hostKeyProbe: authorization.hostKeyProbe, forAuthentication: false)
        guard current == authorization else { throw SSHAuthenticationError.stale }
    }

    public func routeReadiness(workspaceID: UUID,
                               support: WorkspaceDocument.RouteSupport = .offlineOnly) throws -> [WorkspaceDocument.RouteReadiness] {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }) else { throw FTError.stale }
            return try readiness(document: saved.document(), workspaceID: workspaceID,
                available: availableCredentials(saved, catalog: catalog), findings: saved.findings, catalog: catalog, support: support)
        }
    }

    private func readiness(document: WorkspaceDocument, workspaceID: UUID?, available: Set<String>,
                           findings: [InstalledWorkspace.PortabilityFinding], catalog: Catalog,
                           support: WorkspaceDocument.RouteSupport, certificateTime: Date? = Date(),
                           sourceDocument: WorkspaceDocument? = nil) throws -> [WorkspaceDocument.RouteReadiness] {
        let saved = catalog.workspaces.first(where: { $0.id == workspaceID })
        let imported = try sourceDocument ?? saved?.importedDocument() ?? document
        var blocked = WorkspacePortabilityPolicy.blockedRouteIDs(in: imported,
            requiredEntityIDs: Set(findings.filter { $0.disposition == 1 }.map(\.entityID)))
        if let saved {
            let reviewRequired = try WorkspaceDeviceKeyOverlay.reviewRequiredRouteIDs(imported: imported,
                assignments: saved.deviceKeyAssignments)
            blocked.formUnion(WorkspacePortabilityPolicy.blockedRouteIDs(in: document,
                requiredEntityIDs: reviewRequired.intersection(Set(document.routes.map(\.id)))))
        }
        let rejected = hostRevocations(workspaceID, document: document, catalog: catalog)
        let required = workspaceID.map { hostRequirements($0, catalog: catalog) } ?? [:]
        let algorithms = workspaceID.map { hostAlgorithmPolicies($0, catalog: catalog) } ?? [:]
        let sources = try workspaceID.map { try hostRevocationSources($0, catalog: catalog) } ?? [:]
        let trustIDs = Set(document.hostTrust.map(\.id))
        return try document.routes.map { route in
            let state = try document.readiness(forRouteID: route.id, availableCredentialIDs: available,
                reviewedTrustIDs: trustIDs, revokedCredentialFingerprints: catalog.revokedFingerprints,
                support: support, revokedHostKeysByTrustScope: rejected, requiredHostCapabilitiesByTrustScope: required,
                hostAlgorithmPoliciesByTrustScope: algorithms,
                hostRevocationSourcesByTrustScope: sources,
                certificateTime: certificateTime)
            var issues = state.issues
            if blocked.contains(route.id), !issues.contains(.unsupportedRequirement) { issues.append(.unsupportedRequirement) }
            return .init(routeID: route.id, usableCredentialIDs: state.usableCredentialIDs, issues: issues)
        }
    }

    public func revokedHostKeys(workspaceID: UUID) throws -> [String: Set<WorkspaceDocument.HostKey>] {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }) else { throw FTError.stale }
            return hostRevocations(workspaceID, document: try saved.document(), catalog: catalog)
        }
    }

    public func requiredHostCapabilities(workspaceID: UUID) throws -> [String: Set<String>] {
        try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            guard catalog.workspaces.contains(where: { $0.id == workspaceID }) else { throw FTError.stale }
            return hostRequirements(workspaceID, catalog: catalog)
        }
    }

    /// Obtain current effective restrictions before a fresh peer handshake,
    /// including a deliberately untrusted first-use probe. This reads no
    /// protected-key metadata and does not require an existing positive pin.
    public func hostAlgorithmPolicy(workspaceID: UUID, expectedRevision: UUID, routeID: String,
        support: WorkspaceDocument.RouteSupport) throws -> WorkspaceHostAlgorithmPolicy {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let context = try hostPolicyContext(workspaceID: workspaceID, expectedRevision: expectedRevision,
                routeID: routeID, support: support, catalog: catalog)
            let policy = try context.document.hostAlgorithmPolicy(forTrustID: context.trust.id,
                additional: hostAlgorithmPolicies(workspaceID, catalog: catalog))
            guard policy.requiredCapabilities.isSubset(of: support.capabilities),
                  policy.transport.hasSupportedAlgorithms(keyExchangeAlgorithms: support.keyExchangeAlgorithms,
                    ciphers: support.ciphers, macs: support.macs) else {
                throw SSHAuthenticationError.denied
            }
            return policy
        }
    }

    /// Public snapshots only. This also works before first-use trust exists,
    /// and carries every previously accepted source for the exact host scope.
    public func hostRevocationSources(workspaceID: UUID, expectedRevision: UUID, routeID: String,
        support: WorkspaceDocument.RouteSupport) throws -> [WorkspaceHostRevocationSource] {
        try Task.checkCancellation()
        return try persistence.withExclusiveAccess {
            var catalog = try readCatalog()
            try recover(catalog: &catalog)
            let context = try hostPolicyContext(workspaceID: workspaceID, expectedRevision: expectedRevision,
                routeID: routeID, support: support, catalog: catalog)
            let sources = try context.document.hostRevocationSources(forTrustID: context.trust.id,
                additional: hostRevocationSources(workspaceID, catalog: catalog))
            guard sources.isEmpty || support.capabilities.contains(WorkspaceDocument.hostRevocationCapability) else {
                throw SSHAuthenticationError.denied
            }
            return sources
        }
    }

    private func hostPolicyContext(workspaceID: UUID, expectedRevision: UUID, routeID: String,
        support: WorkspaceDocument.RouteSupport, catalog: Catalog)
        throws -> (document: WorkspaceDocument, trust: WorkspaceDocument.HostTrust) {
        guard let saved = catalog.workspaces.first(where: { $0.id == workspaceID }),
              saved.revision == expectedRevision else { throw SSHAuthenticationError.stale }
        let document = try saved.document()
        guard let route = document.routes.first(where: { $0.id == routeID }),
              let trust = document.hostTrust.first(where: { $0.id == route.trustID }) else {
            throw SSHAuthenticationError.stale
        }
        let required = Set(route.requiredCapabilities)
            .union(document.hostTrust.filter { $0.canonicalTrustScope == trust.canonicalTrustScope }
                .flatMap(\.requiredPolicyRequirements))
            .union(hostRequirements(workspaceID, catalog: catalog)[trust.canonicalTrustScope] ?? [])
        guard route.requiredExtensions.isEmpty, !required.contains(where: { $0.hasPrefix("extension:") }),
              required.isSubset(of: support.capabilities) else { throw SSHAuthenticationError.denied }
        let blocked = WorkspacePortabilityPolicy.blockedRouteIDs(in: try saved.importedDocument(),
            requiredEntityIDs: Set(saved.findings.filter { $0.disposition == 1 }.map(\.entityID)))
        guard !blocked.contains(routeID) else { throw SSHAuthenticationError.denied }
        return (document, trust)
    }

    /// Every refusal in force, or with `savedOnly` the ones the catalog holds.
    private func hostRevocations(_ workspaceID: UUID?, document: WorkspaceDocument, catalog: Catalog,
                                 savedOnly: Bool = false) -> [String: Set<WorkspaceDocument.HostKey>] {
        var result: [String: Set<WorkspaceDocument.HostKey>] = [:]
        for revocation in catalog.scopedHostRevocations.union(savedOnly ? [] : processScopedHostRevocations)
        where revocation.workspaceID == workspaceID {
            result[revocation.scope, default: []].insert(revocation.key)
        }
        let endpoints = catalog.hostRevocations.union(savedOnly ? [] : processHostRevocations)
        for trust in document.hostTrust {
            result[trust.canonicalTrustScope, default: []].formUnion(endpoints.filter {
                $0.host == trust.host && $0.port == trust.port
            }.map(\.key))
        }
        return result
    }

    private func hostRequirements(_ workspaceID: UUID, catalog: Catalog) -> [String: Set<String>] {
        var result: [String: Set<String>] = [:]
        for requirement in catalog.hostRequirements where requirement.workspaceID == workspaceID {
            result[requirement.scope, default: []].insert(requirement.capability)
        }
        return result
    }

    private func hostAlgorithmPolicies(_ workspaceID: UUID, catalog: Catalog) -> [String: WorkspaceHostAlgorithmPolicy] {
        Dictionary(uniqueKeysWithValues: catalog.hostAlgorithmPolicies.filter { $0.workspaceID == workspaceID }
            .map { ($0.scope, $0.policy) })
    }

    private func hostRevocationSources(_ workspaceID: UUID, catalog: Catalog)
        throws -> [String: [WorkspaceHostRevocationSource]] {
        var resources: [String: WorkspaceHostRevocationSource] = [:]
        for entry in catalog.hostRevocationSources where entry.workspaceID == workspaceID {
            let key = WorkspaceDocument.revocationSnapshotKey(entry.source)
            guard resources.updateValue(entry.source, forKey: key) == nil else { throw WorkspaceStoreError.corruptStore }
        }
        var result: [String: [WorkspaceHostRevocationSource]] = [:]
        for entry in catalog.hostRevocationSourceScopes where entry.workspaceID == workspaceID {
            guard result[entry.scope] == nil, !entry.sourceKeys.isEmpty, entry.sourceKeys.count <= 256,
                  Set(entry.sourceKeys).count == entry.sourceKeys.count else { throw WorkspaceStoreError.corruptStore }
            result[entry.scope] = try entry.sourceKeys.sorted().map {
                guard let source = resources[$0] else { throw WorkspaceStoreError.corruptStore }
                return source
            }
        }
        return result
    }

    private static func validHostRequirement(_ value: String) -> Bool {
        let identifier = value.hasPrefix("extension:") ? String(value.dropFirst(10)) : value
        return (try? WorkspaceDocument.identifier(identifier)) != nil
    }

    private func validateIdentity(_ digest: Data, transferID: Data?) throws {
        guard digest.count == 32, transferID == nil || transferID?.count == 16 else { throw WorkspaceStoreError.reviewRequired }
    }

    private func matchingWorkspace(_ document: WorkspaceDocument, in catalog: Catalog) throws -> InstalledWorkspace? {
        try catalog.workspaces.first {
            let saved = try $0.document()
            return saved.exporterID == document.exporterID && saved.id == document.id
        }
    }

    private func acceptedImport(_ document: WorkspaceDocument, catalog: Catalog) -> AcceptedImport? {
        catalog.acceptedImports.first { $0.exporterID == document.exporterID && $0.bundleID == document.bundleID }
    }

    private func assessment(_ document: WorkspaceDocument, envelopeDigest: Data, transferID: Data?,
                            catalog: Catalog, portability: [AirGapArchive.Portability] = []) throws -> WorkspaceImportAssessment {
        let old = try matchingWorkspace(document, in: catalog)
        let rollback = try checkHistory(document, digest: envelopeDigest, transferID: transferID, old: old, catalog: catalog)
        let oldIDs = try old.map { Set(try $0.document().machines.map(\.id)) } ?? []
        let revoked = hostRevocations(old?.id, document: document, catalog: catalog)
        return .init(existingWorkspace: old, firstAcceptedRevision: acceptedImport(document, catalog: catalog)?.firstAcceptedRevision,
                     requiresRollbackApproval: rollback, removesMachines: !oldIDs.isSubset(of: Set(document.machines.map(\.id))),
                     preservedHostRevocationCount: revoked.values.reduce(0) { $0 + $1.count },
                     preservedHostRevocationSourcesByTrustScope: try old.map { try hostRevocationSources($0.id, catalog: catalog) } ?? [:],
                     preservedHostRequirementCount: catalog.hostRequirements.filter { $0.workspaceID == old?.id }.count,
                     changeReview: try old.map { saved in
                         try WorkspaceChangeReview(previous: saved.importedDocument(), incoming: document,
                             previousPortability: saved.findings.map {
                                 .init(entityID: $0.entityID, setting: $0.setting, disposition: $0.disposition, reason: $0.reason)
                             }, incomingPortability: portability)
                     },
                     requiresSourceAssociation: old != nil && acceptedImport(document, catalog: catalog) == nil)
    }

    private func checkHistory(_ document: WorkspaceDocument, digest: Data, transferID: Data?,
                              old: InstalledWorkspace?, catalog: Catalog) throws -> Bool {
        guard !document.credentials.contains(where: { catalog.revokedFingerprints.contains($0.fingerprint) }) else {
            throw WorkspaceStoreError.revokedIdentity
        }
        // Reusing an existing protected identity must enforce the same binding
        // as an included private key, even when this archive carries only refs.
        let incoming = Dictionary(grouping: document.credentials, by: \.fingerprint)
        for saved in catalog.workspaces {
            let prior = try saved.document()
            let credentials = Dictionary(uniqueKeysWithValues: prior.credentials.map { ($0.id, $0) })
            for binding in saved.bindings {
                guard let previous = credentials[binding.credentialID] else { throw WorkspaceStoreError.corruptStore }
                for candidate in incoming[binding.fingerprint] ?? [] {
                    guard candidate.algorithm == previous.algorithm else { throw FTError.malformed("store.credential_identity") }
                }
            }
        }
        let accepted = acceptedImport(document, catalog: catalog)
        if let accepted {
            guard accepted.workspaceID == document.id, accepted.envelopeDigest == digest,
                  accepted.transferID == nil || transferID == nil || accepted.transferID == transferID else {
                throw WorkspaceStoreError.immutableExportConflict
            }
        }
        for prior in catalog.acceptedImports where prior.envelopeDigest == digest || (transferID != nil && prior.transferID == transferID) {
            guard prior.envelopeDigest == digest, prior.exporterID == document.exporterID,
                  prior.workspaceID == document.id, prior.bundleID == document.bundleID,
                  prior.transferID == nil || transferID == nil || prior.transferID == transferID else {
                throw WorkspaceStoreError.immutableExportConflict
            }
        }
        guard accepted != nil || catalog.acceptedImports.count < Self.importHistoryLimit else { throw WorkspaceStoreError.importHistoryFull }
        return accepted != nil && old?.envelopeDigest != digest
    }

    private static func migrateVersionOneWorkspace(_ saved: InstalledWorkspace) throws -> InstalledWorkspace {
        var root = try StrictJSON.decode(saved.manifest).object()
        var workspace = try root.required("workspace").object()
        var changed = false
        let routes = try workspace.required("routes").array().map { value -> JSONValue in
            var route = try value.object()
            if let singular = route.removeValue(forKey: "credential_ref") {
                guard route["credential_refs"] == nil, route["authentication_methods"] == nil else { throw WorkspaceStoreError.corruptStore }
                _ = try WorkspaceDocument.identifier(singular.string())
                route["credential_refs"] = .array([singular])
                route["authentication_methods"] = .array([.string("publickey")])
                changed = true
            }
            return .object(route)
        }
        let trusts = try workspace.required("host_trust").array().map { value -> JSONValue in
            var trust = try value.object()
            if trust["revoked_keys"] == nil { trust["revoked_keys"] = .array([]); changed = true }
            return .object(trust)
        }
        let manifest: Data
        if changed {
            workspace["routes"] = .array(routes); workspace["host_trust"] = .array(trusts)
            root["workspace"] = .object(workspace)
            manifest = try WorkspaceDocument(data: StrictJSON.encode(.object(root))).raw
        } else { manifest = try WorkspaceDocument(data: saved.manifest).raw }
        return .init(id: saved.id, revision: saved.revision, manifest: manifest, envelopeDigest: saved.envelopeDigest,
                     bindings: saved.bindings, inactiveSettings: saved.inactiveSettings, findings: saved.findings, connectLater: saved.connectLater)
    }

    private func receipt(_ workspace: InstalledWorkspace, requested: [String], available: Set<String>, cleanupPending: Bool) -> WorkspaceImportReceipt {
        // The manifest was validated before publication; no fallible Keychain
        // operation is allowed to disguise a committed transaction as rollback.
        let missing = requested.filter { !available.contains($0) }
        return .init(workspace: workspace, missingCredentialIDs: missing, cleanupPending: cleanupPending)
    }
    private func encode<T: Encodable>(_ value: T, limit: Int) throws -> Data {
        let result = try JSONEncoder().encode(value)
        guard result.count <= limit else { throw FTError.limit("store.bytes") }
        return result
    }
    private func readCatalog() throws -> Catalog {
        guard let data = try persistence.read(.catalog, limit: Self.catalogLimit) else {
            validatedCatalog = nil
            return Catalog()
        }
        if let cached = validatedCatalog, cached.bytes == data { return cached.value }
        validatedCatalog = nil
        guard let catalog = try? JSONDecoder().decode(Catalog.self, from: data), catalog.version == 12,
              catalog.workspaces.count <= 32, catalog.revokedFingerprints.count <= 4096,
              catalog.revokedFingerprints.allSatisfy({ (try? WorkspaceDocument.fingerprint($0)) != nil }),
              catalog.acceptedImports.count <= Self.importHistoryLimit, catalog.hostRevocations.count <= Self.hostRevocationLimit,
              catalog.scopedHostRevocations.count <= Self.scopedHostRevocationLimit,
              catalog.hostRequirements.count <= Self.hostRequirementLimit,
              catalog.hostAlgorithmPolicies.count <= Self.hostAlgorithmPolicyLimit,
              catalog.hostRevocationSources.count <= Self.hostRevocationSourceLimit,
              catalog.hostRevocationSourceScopes.count <= Self.hostRevocationScopeLimit,
              catalog.machineConnectionPreferences.count <= Self.connectionPreferenceLimit,
              catalog.groupNavigationPreferences.count <= Self.navigationPreferenceLimit,
              Set(catalog.workspaces.map(\.id)).count == catalog.workspaces.count,
              Set(catalog.workspaces.map(\.revision)).count == catalog.workspaces.count else { throw WorkspaceStoreError.corruptStore }
        var namespaces = Set<[String]>()
        var accountIdentities: [String: [String]] = [:]
        let workspaceIDs = Set(catalog.workspaces.map(\.id))
        var preferenceIDs = Set<[String]>()
        for preference in catalog.machineConnectionPreferences {
            guard workspaceIDs.contains(preference.workspaceID),
                  (try? WorkspaceDocument.identifier(preference.machineID)) != nil,
                  preferenceIDs.insert([preference.workspaceID.uuidString, preference.machineID]).inserted else {
                throw WorkspaceStoreError.corruptStore
            }
        }
        let navigationByWorkspace = Dictionary(grouping: catalog.groupNavigationPreferences, by: \.workspaceID)
        guard Set(navigationByWorkspace.keys).isSubset(of: workspaceIDs) else { throw WorkspaceStoreError.corruptStore }
        var bundleIDs = Set<[String]>(), transferIDs = Set<Data>(), digests = Set<Data>()
        for export in catalog.acceptedImports {
            guard (try? WorkspaceDocument.identifier(export.exporterID)) != nil,
                  (try? WorkspaceDocument.identifier(export.workspaceID)) != nil,
                  (try? WorkspaceDocument.identifier(export.bundleID)) != nil,
                  export.envelopeDigest.count == 32, digests.insert(export.envelopeDigest).inserted,
                  export.transferID == nil || export.transferID?.count == 16,
                  bundleIDs.insert([export.exporterID, export.bundleID]).inserted else { throw WorkspaceStoreError.corruptStore }
            if let transferID = export.transferID, !transferIDs.insert(transferID).inserted { throw WorkspaceStoreError.corruptStore }
        }
        for revocation in catalog.hostRevocations {
            guard revocation.port > 0, (try? WorkspaceDocument.host(revocation.host)) == revocation.host else {
                throw WorkspaceStoreError.corruptStore
            }
        }
        for revocation in catalog.scopedHostRevocations {
            guard workspaceIDs.contains(revocation.workspaceID), !revocation.scope.isEmpty,
                  revocation.scope.utf8.count <= FTLimit.text + 64 else { throw WorkspaceStoreError.corruptStore }
        }
        for requirement in catalog.hostRequirements {
            guard workspaceIDs.contains(requirement.workspaceID), !requirement.scope.isEmpty,
                  requirement.scope.utf8.count <= FTLimit.text + 64,
                  Self.validHostRequirement(requirement.capability) else { throw WorkspaceStoreError.corruptStore }
            if requirement.capability == WorkspaceDocument.hostAlgorithmPolicyCapability
                || requirement.capability == WorkspaceDocument.transportAlgorithmPolicyCapability {
                guard catalog.hostAlgorithmPolicies.contains(where: {
                    $0.workspaceID == requirement.workspaceID && $0.scope == requirement.scope
                        && $0.policy.requiredCapabilities.contains(requirement.capability)
                }) else { throw WorkspaceStoreError.corruptStore }
            }
            if requirement.capability == WorkspaceDocument.hostRevocationCapability {
                guard catalog.hostRevocationSourceScopes.contains(where: {
                    $0.workspaceID == requirement.workspaceID && $0.scope == requirement.scope
                }) else { throw WorkspaceStoreError.corruptStore }
            }
        }
        var algorithmScopes = Set<[String]>()
        for entry in catalog.hostAlgorithmPolicies {
            guard workspaceIDs.contains(entry.workspaceID), !entry.scope.isEmpty,
                  entry.scope.utf8.count <= FTLimit.text + 64, entry.policy.isConstrained,
                  algorithmScopes.insert([entry.workspaceID.uuidString, entry.scope]).inserted,
                  entry.policy.requiredCapabilities.allSatisfy({ capability in
                      catalog.hostRequirements.contains(.init(workspaceID: entry.workspaceID, scope: entry.scope,
                        capability: capability))
                  }) else { throw WorkspaceStoreError.corruptStore }
        }
        var sourceKeys = Set<[String]>(), sourceScopes = Set<[String]>()
        for entry in catalog.hostRevocationSources {
            guard workspaceIDs.contains(entry.workspaceID),
                  sourceKeys.insert([entry.workspaceID.uuidString, WorkspaceDocument.revocationSnapshotKey(entry.source)]).inserted else {
                throw WorkspaceStoreError.corruptStore
            }
        }
        var referencedSourceKeys = Set<[String]>()
        for entry in catalog.hostRevocationSourceScopes {
            guard workspaceIDs.contains(entry.workspaceID), !entry.scope.isEmpty,
                  entry.scope.utf8.count <= FTLimit.text + 64,
                  sourceScopes.insert([entry.workspaceID.uuidString, entry.scope]).inserted,
                  !entry.sourceKeys.isEmpty, entry.sourceKeys.count <= 256,
                  Set(entry.sourceKeys).count == entry.sourceKeys.count,
                  catalog.hostRequirements.contains(.init(workspaceID: entry.workspaceID, scope: entry.scope,
                    capability: WorkspaceDocument.hostRevocationCapability)) else { throw WorkspaceStoreError.corruptStore }
            for key in entry.sourceKeys {
                let bound = [entry.workspaceID.uuidString, key]
                guard sourceKeys.contains(bound) else { throw WorkspaceStoreError.corruptStore }
                referencedSourceKeys.insert(bound)
            }
        }
        guard sourceKeys == referencedSourceKeys else { throw WorkspaceStoreError.corruptStore }
        for workspace in catalog.workspaces {
            let document = try workspace.document()
            let sourceHistory = try hostRevocationSources(workspace.id, catalog: catalog)
            for sources in sourceHistory.values {
                _ = try sources.reduce(WorkspaceHostRevocationPolicy.empty) { try $0.unioning($1.policy) }
            }
            let groups = Dictionary(uniqueKeysWithValues: document.groups.map { ($0.id, $0) })
            var navigationIDs = Set<String>()
            for preference in navigationByWorkspace[workspace.id] ?? [] {
                guard let group = groups[preference.groupID], preference.machineIDs.count <= 128,
                      Set(preference.machineIDs).count == preference.machineIDs.count,
                      Set(preference.machineIDs) == Set(group.machineOrder),
                      navigationIDs.insert(preference.groupID).inserted else { throw WorkspaceStoreError.corruptStore }
            }
            guard workspace.envelopeDigest.count == 32, workspace.bindings.count <= 256,
                  workspace.inactiveSettings.count <= 1024, workspace.findings.count <= 1024,
                  namespaces.insert([document.exporterID, document.id]).inserted else { throw WorkspaceStoreError.corruptStore }
            guard catalog.acceptedImports.contains(where: {
                $0.exporterID == document.exporterID && $0.workspaceID == document.id && $0.bundleID == document.bundleID && $0.envelopeDigest == workspace.envelopeDigest
            }) else { throw WorkspaceStoreError.corruptStore }
            for trust in document.hostTrust {
                guard trust.revokedKeys.allSatisfy({
                    catalog.hostRevocations.contains(.init(host: trust.host, port: trust.port, key: $0)) &&
                    catalog.scopedHostRevocations.contains(.init(workspaceID: workspace.id, scope: trust.canonicalTrustScope, key: $0))
                }) else {
                    throw WorkspaceStoreError.corruptStore
                }
                guard trust.requiredPolicyRequirements.allSatisfy({ catalog.hostRequirements.contains(.init(workspaceID: workspace.id, scope: trust.canonicalTrustScope, capability: $0)) }) else {
                    throw WorkspaceStoreError.corruptStore
                }
                if trust.algorithmPolicy.isConstrained {
                    guard let historical = catalog.hostAlgorithmPolicies.first(where: {
                        $0.workspaceID == workspace.id && $0.scope == trust.canonicalTrustScope
                    }), historical.policy.isAtLeastAsRestrictive(as: trust.algorithmPolicy) else {
                        throw WorkspaceStoreError.corruptStore
                    }
                }
                for source in try document.hostRevocationSources(forTrustID: trust.id) {
                    guard sourceHistory[trust.canonicalTrustScope]?.contains(where: {
                        WorkspaceDocument.sameRevocationSnapshot($0, source)
                    }) == true else { throw WorkspaceStoreError.corruptStore }
                }
            }
            let refs = Dictionary(uniqueKeysWithValues: document.credentials.map { ($0.id, $0.fingerprint) })
            guard Set(workspace.bindings.map(\.credentialID)).count == workspace.bindings.count else { throw WorkspaceStoreError.corruptStore }
            guard workspace.deviceKeys.allSatisfy({ key in workspace.bindings.contains {
                $0.credentialID == key.id && $0.fingerprint == key.fingerprint
            } }) else { throw WorkspaceStoreError.corruptStore }
            for binding in workspace.bindings {
                guard refs[binding.credentialID] == binding.fingerprint, Self.validAccount(binding.account) else {
                    throw WorkspaceStoreError.corruptStore
                }
                guard let credential = document.credentials.first(where: { $0.id == binding.credentialID }) else { throw WorkspaceStoreError.corruptStore }
                let identity = [credential.algorithm, binding.fingerprint]
                if let previous = accountIdentities[binding.account], previous != identity { throw WorkspaceStoreError.corruptStore }
                accountIdentities[binding.account] = identity
            }
        }
        // Publish only after all history, ownership and policy invariants above
        // pass. Failure never authorizes deleting journal-owned credentials.
        if catalog.needsSanitizedPublication {
            try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
        } else {
            validatedCatalog = (data, catalog)
        }
        return catalog
    }
    private static func validAccount(_ account: String, transaction: UUID? = nil) -> Bool {
        let parts = account.split(separator: ":", omittingEmptySubsequences: false)
        guard parts.count == 3, parts[0] == "ft-import", let id = UUID(uuidString: String(parts[1])),
              parts[1] == Substring(id.uuidString), let number = Int(parts[2]), (0..<256).contains(number),
              parts[2] == Substring(String(number)) else { return false }
        return transaction == nil || transaction == id
    }
    private func recover(catalog: inout Catalog) throws {
        guard let data = try persistence.read(.journal, limit: Self.journalLimit) else { return }
        guard let journal = try? JSONDecoder().decode(Journal.self, from: data), journal.version == 1,
              journal.newAccounts.count <= 256, Set(journal.newAccounts).count == journal.newAccounts.count,
              journal.retiredAccounts.count <= 256, Set(journal.retiredAccounts).count == journal.retiredAccounts.count,
              journal.newAccounts.allSatisfy({ Self.validAccount($0, transaction: journal.transaction) }),
              journal.retiredAccounts.allSatisfy({ Self.validAccount($0) }) else {
            throw WorkspaceStoreError.corruptStore
        }
        let reachable = Set(catalog.workspaces.flatMap { $0.bindings.map(\.account) })
        // Readback alone is NOT durability: a write may have renamed the file
        // before its fsync failed. Reaffirm the selected catalog durably before
        // deleting either retired or abandoned keys, or removing its journal.
        // Failure here retains both generations and the recovery authority.
        try persistence.write(encode(catalog, limit: Self.catalogLimit), to: .catalog)
        for account in Set(journal.newAccounts + journal.retiredAccounts) where !reachable.contains(account) {
            try vault.remove(account: account)
        }
        // Referenced keys survive even when publication happened before an error.
        // Unknown/corrupt catalog state fails above, before this deletion path.
        try persistence.removeJournal()
    }
}

/// Private application-support storage, no imported filenames or arbitrary paths.
/// File descriptors stay inside one synchronous call; no borrowed buffers escape.
/// rename + file/directory fsync give the store's old-or-new publication contract.
public struct FileWorkspacePersistence: WorkspacePersistence {
    private let root: URL
    public init(directory: URL) throws {
        guard directory.isFileURL else { throw FTError.storage }
        root = directory.standardizedFileURL
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        #if os(iOS)
        try FileManager.default.setAttributes([.protectionKey: FileProtectionType.complete], ofItemAtPath: root.path)
        #endif
        var url = root
        var values = URLResourceValues(); values.isExcludedFromBackup = true
        try url.setResourceValues(values)
    }
    public func withExclusiveAccess<T>(_ body: () throws -> T) throws -> T {
        let fd = root.appendingPathComponent("store.lock").path.withCString {
            open($0, O_CREAT | O_RDWR | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK, 0o600)
        }
        guard fd >= 0 else { throw FTError.storage }
        defer { _ = close(fd) }
        try requireRegularFile(fd)
        guard flock(fd, LOCK_EX | LOCK_NB) == 0 else { throw WorkspaceStoreError.busy }
        defer { _ = flock(fd, LOCK_UN) }
        return try body()
    }
    public func read(_ slot: WorkspaceStorageSlot, limit: Int) throws -> Data? {
        guard limit > 0, limit <= 16 * 1024 * 1024 else { throw FTError.limit("store.read_limit") }
        let url = path(slot)
        // Check the opened descriptor. Nonblocking open lets us reject a
        // special file without waiting for it to become readable.
        let fd = url.path.withCString { open($0, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK) }
        if fd < 0 {
            if errno == ENOENT { return nil }
            throw FTError.storage
        }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        defer { try? handle.close() }
        try requireRegularFile(fd)
        var result = Data()
        while let chunk = try handle.read(upToCount: min(65536, limit + 1 - result.count)), !chunk.isEmpty {
            result += chunk
            guard result.count <= limit else { throw FTError.limit("store.read") }
        }
        return result
    }
    public func write(_ data: Data, to slot: WorkspaceStorageSlot) throws {
        guard data.count <= (slot == .journal ? 128 * 1024 : 16 * 1024 * 1024) else { throw FTError.limit("store.write") }
        let destination = path(slot)
        #if os(iOS)
        try data.write(to: destination, options: [.atomic, .completeFileProtection])
        #else
        try data.write(to: destination, options: .atomic)
        #endif
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: destination.path)
        let handle = try FileHandle(forWritingTo: destination)
        defer { try? handle.close() }
        try handle.synchronize()
        try synchronizeDirectory()
    }
    public func removeJournal() throws {
        do { try FileManager.default.removeItem(at: path(.journal)) }
        catch CocoaError.fileNoSuchFile { return }
        try synchronizeDirectory()
    }
    private func requireRegularFile(_ fd: Int32) throws {
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_mode & mode_t(S_IFMT) == mode_t(S_IFREG) else {
            throw FTError.storage
        }
    }
    private func path(_ slot: WorkspaceStorageSlot) -> URL { root.appendingPathComponent(slot.rawValue + ".json") }
    private func synchronizeDirectory() throws {
        let fd = root.path.withCString { open($0, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW) }
        guard fd >= 0 else { throw FTError.storage }
        defer { _ = close(fd) }
        guard fsync(fd) == 0 else { throw FTError.storage }
    }
}

