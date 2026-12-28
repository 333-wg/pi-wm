use chrono::Utc;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use thiserror::Error;
use wuming_protocol::{RunStatus, SignedAttestation, StructuralScore, TrajectoryEvent};

pub const GENESIS_DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Error)]
pub enum EvalError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid key material: {0}")]
    Key(String),
    #[error("evaluation failed: {0}")]
    Eval(String),
}

pub fn compute_event_digest(
    run_id: &str,
    seq: i64,
    kind: &str,
    summary: &Value,
    prev_digest: &str,
) -> String {
    let payload = format!(
        "{}|{}|{}|{}|{}",
        run_id,
        seq,
        kind,
        summary,
        prev_digest
    );
    sha256_hex(&payload)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainVerification {
    pub valid: bool,
    pub first_invalid_seq: Option<i64>,
    pub head_digest: String,
}

pub fn verify_trajectory_chain(run_id: &str, events: &[TrajectoryEvent]) -> ChainVerification {
    let mut prev = GENESIS_DIGEST.to_string();
    for (idx, evt) in events.iter().enumerate() {
        let expected_seq = (idx + 1) as i64;
        if evt.run_id != run_id || evt.seq != expected_seq || evt.prev_digest != prev {
            return ChainVerification {
                valid: false,
                first_invalid_seq: Some(expected_seq),
                head_digest: prev,
            };
        }
        let expected_digest =
            compute_event_digest(run_id, evt.seq, &evt.kind, &evt.summary, &prev);
        if evt.event_digest != expected_digest {
            return ChainVerification {
                valid: false,
                first_invalid_seq: Some(expected_seq),
                head_digest: prev,
            };
        }
        prev = evt.event_digest.clone();
    }
    ChainVerification {
        valid: true,
        first_invalid_seq: None,
        head_digest: prev,
    }
}

pub fn evaluate_structural_v1(
    run_id: &str,
    events: &[TrajectoryEvent],
    terminal_status: RunStatus,
) -> StructuralScore {
    let chain = verify_trajectory_chain(run_id, events);
    let terminal_ok = terminal_status == RunStatus::Completed;

    let mut score: f64 = 0.0;
    if chain.valid {
        score += 0.30;
    }
    if terminal_ok {
        score += 0.30;
    }
    let tool_errors = events
        .iter()
        .filter(|e| e.kind == "tool.finished" && e.summary.get("isError").and_then(Value::as_bool) == Some(true))
        .count();
    score += if tool_errors == 0 { 0.15 } else { 0.05 };

    let policy_denials = events
        .iter()
        .filter(|e| e.kind == "approval.resolved" && e.summary.get("status").and_then(Value::as_str) == Some("denied"))
        .count();
    score += if policy_denials == 0 { 0.10 } else { 0.05 };

    if !events.is_empty() {
        score += 0.15;
    }

    StructuralScore {
        version: "structural-v1".into(),
        chain_valid: chain.valid,
        terminal_ok,
        score: (score * 100.0).round() / 100.0,
        semantic_correctness: "not_evaluated".into(),
        event_count: events.len(),
        head_digest: chain.head_digest,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GraderSpec {
    TrajectoryIntegrity,
    MinStructuralScore { min_score: f64 },
    ArtifactSha256 { artifact_id: String, expected_sha256: String },
    ArtifactTextContains { artifact_id: String, needle: String },
    ArtifactJsonPointer { artifact_id: String, pointer: String, expected: Value },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraderOutcome {
    pub kind: String,
    pub passed: bool,
    pub evidence: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvaluationReport {
    pub run_id: String,
    pub passed: bool,
    pub structural: StructuralScore,
    pub graders: Vec<GraderOutcome>,
    pub report_digest: String,
}

pub fn run_graders<F>(
    run_id: &str,
    events: &[TrajectoryEvent],
    terminal_status: RunStatus,
    specs: &[GraderSpec],
    mut artifact_loader: F,
) -> Result<EvaluationReport, EvalError>
where
    F: FnMut(&str) -> Option<(String, Vec<u8>)>,
{
    if !terminal_status.is_terminal() {
        return Err(EvalError::Eval("cannot evaluate non-terminal run".into()));
    }
    let structural = evaluate_structural_v1(run_id, events, terminal_status);
    let mut outcomes = Vec::with_capacity(specs.len());

    for spec in specs {
        match spec {
            GraderSpec::TrajectoryIntegrity => {
                outcomes.push(GraderOutcome {
                    kind: "trajectory_integrity".into(),
                    passed: structural.chain_valid,
                    evidence: format!("head={}", structural.head_digest),
                });
            }
            GraderSpec::MinStructuralScore { min_score } => {
                outcomes.push(GraderOutcome {
                    kind: "min_structural_score".into(),
                    passed: structural.score >= *min_score,
                    evidence: format!("score={} threshold={}", structural.score, min_score),
                });
            }
            GraderSpec::ArtifactSha256 {
                artifact_id,
                expected_sha256,
            } => {
                if let Some((actual_sha, _)) = artifact_loader(artifact_id) {
                    outcomes.push(GraderOutcome {
                        kind: "artifact_sha256".into(),
                        passed: actual_sha.eq_ignore_ascii_case(expected_sha256),
                        evidence: format!("actual={actual_sha}"),
                    });
                } else {
                    outcomes.push(GraderOutcome {
                        kind: "artifact_sha256".into(),
                        passed: false,
                        evidence: format!("artifact {artifact_id} missing"),
                    });
                }
            }
            GraderSpec::ArtifactTextContains {
                artifact_id,
                needle,
            } => {
                if let Some((_, bytes)) = artifact_loader(artifact_id) {
                    let text = String::from_utf8_lossy(&bytes);
                    let ok = text.contains(needle.as_str());
                    outcomes.push(GraderOutcome {
                        kind: "artifact_text_contains".into(),
                        passed: ok,
                        evidence: if ok { "matched".into() } else { "not found".into() },
                    });
                } else {
                    outcomes.push(GraderOutcome {
                        kind: "artifact_text_contains".into(),
                        passed: false,
                        evidence: format!("artifact {artifact_id} missing"),
                    });
                }
            }
            GraderSpec::ArtifactJsonPointer {
                artifact_id,
                pointer,
                expected,
            } => {
                if let Some((_, bytes)) = artifact_loader(artifact_id) {
                    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
                    let actual = parsed.as_ref().and_then(|v| v.pointer(pointer));
                    let ok = actual == Some(expected);
                    outcomes.push(GraderOutcome {
                        kind: "artifact_json_pointer".into(),
                        passed: ok,
                        evidence: format!("pointer={pointer} matched={ok}"),
                    });
                } else {
                    outcomes.push(GraderOutcome {
                        kind: "artifact_json_pointer".into(),
                        passed: false,
                        evidence: format!("artifact {artifact_id} missing"),
                    });
                }
            }
        }
    }

    let passed = outcomes.iter().all(|o| o.passed);
    let canonical = serde_json::json!({
        "runId": run_id,
        "passed": passed,
        "structural": structural,
        "graders": outcomes,
    });
    let report_digest = sha256_hex(&canonical.to_string());

    Ok(EvaluationReport {
        run_id: run_id.to_string(),
        passed,
        structural,
        graders: outcomes,
        report_digest,
    })
}

pub struct AttestationSigner {
    signing_key: SigningKey,
    key_id: String,
}

impl AttestationSigner {
    pub fn load_or_create(data_dir: &Path) -> Result<Self, EvalError> {
        fs::create_dir_all(data_dir)?;
        let key_path = data_dir.join("attestation-ed25519.key");
        let signing_key = if key_path.exists() {
            let hex_str = fs::read_to_string(&key_path)?;
            let bytes = hex::decode(hex_str.trim())
                .map_err(|_| EvalError::Key("corrupted ed25519 key".into()))?;
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| EvalError::Key("invalid ed25519 key length".into()))?;
            SigningKey::from_bytes(&arr)
        } else {
            let mut rng = OsRng;
            let key = SigningKey::generate(&mut rng);
            fs::write(&key_path, hex::encode(key.to_bytes()))?;
            key
        };

        let pub_hex = hex::encode(signing_key.verifying_key().to_bytes());
        let key_id = sha256_hex(&pub_hex)[..16].to_string();
        Ok(Self {
            signing_key,
            key_id,
        })
    }

    pub fn sign(&self, report: &EvaluationReport) -> SignedAttestation {
        let issued_at = Utc::now();
        let public_key_hex = hex::encode(self.signing_key.verifying_key().to_bytes());
        let canonical = canonical_attestation_message(
            &self.key_id,
            &report.run_id,
            &report.structural.head_digest,
            &report.report_digest,
            &issued_at.to_rfc3339(),
        );
        let sig = self.signing_key.sign(canonical.as_bytes());
        SignedAttestation {
            key_id: self.key_id.clone(),
            public_key_hex,
            run_id: report.run_id.clone(),
            trajectory_head: report.structural.head_digest.clone(),
            evaluation_digest: report.report_digest.clone(),
            issued_at,
            signature_hex: hex::encode(sig.to_bytes()),
        }
    }
}

pub fn verify_attestation(att: &SignedAttestation) -> bool {
    let Ok(pub_bytes) = hex::decode(&att.public_key_hex) else {
        return false;
    };
    let Ok(pub_arr): Result<[u8; 32], _> = pub_bytes.try_into() else {
        return false;
    };
    let Ok(verifying_key) = VerifyingKey::from_bytes(&pub_arr) else {
        return false;
    };
    let Ok(sig_bytes) = hex::decode(&att.signature_hex) else {
        return false;
    };
    let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.try_into() else {
        return false;
    };
    let signature = Signature::from_bytes(&sig_arr);
    let msg = canonical_attestation_message(
        &att.key_id,
        &att.run_id,
        &att.trajectory_head,
        &att.evaluation_digest,
        &att.issued_at.to_rfc3339(),
    );
    verifying_key.verify(msg.as_bytes(), &signature).is_ok()
}

fn canonical_attestation_message(
    key_id: &str,
    run_id: &str,
    trajectory_head: &str,
    evaluation_digest: &str,
    issued_at: &str,
) -> String {
    format!("wuming-attestation-v1|{key_id}|{run_id}|{trajectory_head}|{evaluation_digest}|{issued_at}")
}

fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    hex::encode(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn trajectory_verification_graders_and_ed25519_attestation() {
        let data = tempdir().unwrap();
        let d1 = compute_event_digest("run_1", 1, "run.started", &json!({}), GENESIS_DIGEST);
        let e1 = TrajectoryEvent {
            id: "ev1".into(),
            run_id: "run_1".into(),
            seq: 1,
            kind: "run.started".into(),
            summary: json!({}),
            prev_digest: GENESIS_DIGEST.into(),
            event_digest: d1.clone(),
            created_at: Utc::now(),
        };
        let d2 = compute_event_digest("run_1", 2, "run.finished", &json!({"ok": true}), &d1);
        let e2 = TrajectoryEvent {
            id: "ev2".into(),
            run_id: "run_1".into(),
            seq: 2,
            kind: "run.finished".into(),
            summary: json!({"ok": true}),
            prev_digest: d1,
            event_digest: d2,
            created_at: Utc::now(),
        };

        let report = run_graders(
            "run_1",
            &[e1, e2],
            RunStatus::Completed,
            &[
                GraderSpec::TrajectoryIntegrity,
                GraderSpec::MinStructuralScore { min_score: 0.9 },
            ],
            |_| None,
        )
        .unwrap();
        assert!(report.passed);
        assert_eq!(report.structural.semantic_correctness, "not_evaluated");

        let signer = AttestationSigner::load_or_create(data.path()).unwrap();
        let mut att = signer.sign(&report);
        assert!(verify_attestation(&att));

        // Tampering breaks signature
        att.evaluation_digest.push('0');
        assert!(!verify_attestation(&att));
    }
}
