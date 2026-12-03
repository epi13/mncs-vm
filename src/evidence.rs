//! Execution evidence.
//!
//! A run emits one `ExecutionRecord`: identities, admitted inputs,
//! terminal outcome, resource observations, effect observations, and
//! digests. Execution is evidence of a bounded observation, never a
//! proof of semantic correctness.

use serde::{Deserialize, Serialize};

use crate::capability::{EffectRequest, EffectResponse};
use crate::outcome::Outcome;
use crate::resource::ResourceUsage;
use crate::value::Value;

/// One observed effect attempt and its result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectObservation {
    pub sequence: u64,
    pub request: EffectRequest,
    pub outcome_tag: String,
    pub response: Option<EffectResponse>,
}

/// Everything a run binds and observes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionRecord {
    pub schema_version: String,
    pub runtime_id: String,
    pub artifact_id: String,
    pub callable_function: String,
    pub callable_name: String,
    pub arguments: Vec<Value>,
    pub admitted_capabilities: Vec<String>,
    pub resource_limits: Vec<crate::resource::ResourceLimit>,
    pub outcome: Outcome,
    pub returned: Vec<Value>,
    pub usage: ResourceUsage,
    pub effects: Vec<EffectObservation>,
    /// sha256 over the canonical JSON of `returned`.
    pub return_digest: String,
    /// sha256 over the canonical JSON of the effect observations.
    pub effects_digest: String,
    /// Retained observation stream for debugger-driven runs (`None`
    /// for unobserved one-shot runs, whose shape is unchanged).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<mncs_model::ExecutionObservationStream>,
}

impl ExecutionRecord {
    pub fn digest_of<T: Serialize>(value: &T) -> String {
        use sha2::{Digest, Sha256};

        struct Sha256Writer(Sha256);

        impl std::io::Write for Sha256Writer {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.update(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut writer = Sha256Writer(Sha256::new());
        serde_json::to_writer(&mut writer, value).expect("evidence is serializable");
        let digest = writer.0.finalize();
        let mut hex = String::with_capacity(7 + digest.len() * 2);
        hex.push_str("sha256:");
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }
}

#[cfg(test)]
mod tests {
    use super::ExecutionRecord;
    use crate::value::Value;

    #[test]
    fn streaming_digest_matches_buffered_artifact_id() {
        let mut cur = Value::finite::<&str>("t", "v::Nil", 0, Vec::new());
        for i in 0..256 {
            let rec = Value::record(
                "mncs:0.2:record-type:test::Item",
                "Item",
                vec![("index", Value::Integer { value: i, bits: 64, signed: false })],
            );
            cur = Value::finite("t", "v::Cons", 1, vec![("head", rec), ("tail", cur)]);
        }
        let buffered = crate::artifact::artifact_id_of(
            &serde_json::to_vec(&cur).expect("buffered json"),
        );
        assert_eq!(ExecutionRecord::digest_of(&cur), buffered);
    }
}
