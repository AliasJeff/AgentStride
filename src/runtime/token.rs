use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use super::{AttemptId, RunId, TaskId};
use crate::domain::Actor;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTaskToken {
    pub workspace_id: String,
    pub run_id: RunId,
    pub durable_task_id: String,
    pub task_id: TaskId,
    pub attempt_id: AttemptId,
    pub worker: Actor,
    pub history_version: u64,
    pub lease_until: String,
    pub signature: String,
}

impl RuntimeTaskToken {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        key: &[u8],
        workspace_id: String,
        run_id: RunId,
        durable_task_id: String,
        task_id: TaskId,
        attempt_id: AttemptId,
        worker: Actor,
        history_version: u64,
        lease_until: String,
    ) -> Result<Self, RuntimeTokenError> {
        if workspace_id.trim().is_empty()
            || durable_task_id.trim().is_empty()
            || lease_until.trim().is_empty()
        {
            return Err(RuntimeTokenError::Invalid(
                "empty runtime task token claim".to_owned(),
            ));
        }
        let mut token = Self {
            workspace_id,
            run_id,
            durable_task_id,
            task_id,
            attempt_id,
            worker,
            history_version,
            lease_until,
            signature: String::new(),
        };
        token.signature = hex::encode(token.mac(key)?.finalize().into_bytes());
        Ok(token)
    }

    pub fn encode(&self) -> Result<String, RuntimeTokenError> {
        let payload = hex::encode(serde_json::to_vec(&self.claims())?);
        Ok(format!("{payload}.{}", self.signature))
    }

    /// Read a token. What it claims means nothing until [`Self::verify`].
    pub fn decode(value: &str) -> Result<Self, RuntimeTokenError> {
        let (payload, signature) = value
            .split_once('.')
            .ok_or_else(|| RuntimeTokenError::Invalid("missing token separator".to_owned()))?;
        let bytes = hex::decode(payload)
            .map_err(|_| RuntimeTokenError::Invalid("token payload is not hex".to_owned()))?;
        let claims: Claims = serde_json::from_slice(&bytes)?;
        Ok(Self {
            workspace_id: claims.workspace_id,
            run_id: claims.run_id,
            durable_task_id: claims.durable_task_id,
            task_id: claims.task_id,
            attempt_id: claims.attempt_id,
            worker: claims.worker,
            history_version: claims.history_version,
            lease_until: claims.lease_until,
            signature: signature.to_owned(),
        })
    }

    pub fn verify(&self, workspace_id: &str, key: &[u8]) -> Result<(), RuntimeTokenError> {
        if self.workspace_id != workspace_id {
            return Err(RuntimeTokenError::WorkspaceMismatch);
        }
        let signature =
            hex::decode(&self.signature).map_err(|_| RuntimeTokenError::SignatureMismatch)?;
        self.mac(key)?
            .verify_slice(&signature)
            .map_err(|_| RuntimeTokenError::SignatureMismatch)
    }

    fn claims(&self) -> Claims {
        Claims {
            workspace_id: self.workspace_id.clone(),
            run_id: self.run_id.clone(),
            durable_task_id: self.durable_task_id.clone(),
            task_id: self.task_id.clone(),
            attempt_id: self.attempt_id.clone(),
            worker: self.worker.clone(),
            history_version: self.history_version,
            lease_until: self.lease_until.clone(),
        }
    }

    fn mac(&self, key: &[u8]) -> Result<HmacSha256, RuntimeTokenError> {
        let mut mac = HmacSha256::new_from_slice(key)
            .map_err(|_| RuntimeTokenError::Invalid("invalid signing key".to_owned()))?;
        mac.update(&serde_json::to_vec(&self.claims())?);
        Ok(mac)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Claims {
    workspace_id: String,
    run_id: RunId,
    durable_task_id: String,
    task_id: TaskId,
    attempt_id: AttemptId,
    worker: Actor,
    history_version: u64,
    lease_until: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeTokenError {
    #[error("invalid runtime task token: {0}")]
    Invalid(String),
    #[error("runtime task token signature mismatch")]
    SignatureMismatch,
    #[error("runtime task token workspace mismatch")]
    WorkspaceMismatch,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::RuntimeTaskToken;
    use crate::{
        domain::Actor,
        runtime::{AttemptId, RunId, TaskId},
    };

    const KEY: &[u8] = b"signing key";

    fn token() -> RuntimeTaskToken {
        RuntimeTaskToken::new(
            KEY,
            "workspace".to_owned(),
            RunId::new("run-1").expect("run"),
            "run-1-task-1".to_owned(),
            TaskId::new("task-1").expect("task"),
            AttemptId::new("attempt-1").expect("attempt"),
            Actor::new("worker-a").expect("actor"),
            4,
            "2026-09-29T00:01:00Z".to_owned(),
        )
        .expect("token")
    }

    #[test]
    fn token_round_trips_and_verifies() {
        let token = token();
        let encoded = token.encode().expect("encode");
        let decoded = RuntimeTaskToken::decode(&encoded).expect("decode");
        assert_eq!(decoded, token);
        decoded
            .verify("workspace", KEY)
            .expect("signature should verify");
    }

    #[test]
    fn a_token_signed_with_what_it_carries_is_rejected() {
        let mut forged = token();
        forged.worker = Actor::new("worker-b").expect("actor");
        let mac = forged.mac(forged.workspace_id.as_bytes()).expect("mac");
        forged.signature = hex::encode(hmac::Mac::finalize(mac).into_bytes());
        assert!(forged.verify("workspace", KEY).is_err());
    }

    #[test]
    fn token_tampering_is_rejected() {
        let token = token();
        let mut encoded = token.encode().expect("encode");
        encoded.push('0');
        let decoded = RuntimeTaskToken::decode(&encoded).expect("decode");
        assert!(decoded.verify("workspace", KEY).is_err());
    }
}
