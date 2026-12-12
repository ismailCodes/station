import Foundation
import LocalAuthentication

/// Native macOS Touch ID / Device Owner Authentication gate for irreversible Station v3 HITL actions
/// (resetting tainted leases, approving high-risk submissions, or unlocking protected personas).
@MainActor
enum BiometricHITL {
    static func authorize(reason: String) async -> Result<String, Error> {
        let ctx = LAContext()
        var authError: NSError?
        let policy: LAPolicy = ctx.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: &authError)
            ? .deviceOwnerAuthenticationWithBiometrics
            : .deviceOwnerAuthentication

        return await withCheckedContinuation { cont in
            ctx.evaluatePolicy(policy, localizedReason: reason) { ok, err in
                if ok {
                    cont.resume(returning: .success("macos_biometric_owner"))
                } else {
                    cont.resume(returning: .failure(
                        err ?? NSError(domain: "BiometricHITL", code: 401, userInfo: [NSLocalizedDescriptionKey: "Biometric approval cancelled"])
                    ))
                }
            }
        }
    }
}
