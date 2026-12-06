use crate::{ApiError, ApiResult};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use canaveral_domain::{
    Collection, Cursor, ErrorCode, ProjectScope, Verifier, WatchGrant, WatchScope,
};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub(crate) enum Owner {
    Account(Uuid),
    Key(Verifier),
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Position {
    List {
        collection: Collection,
        after: Uuid,
    },
    GrantCandidates {
        project: ProjectScope,
        after: Uuid,
    },
    Watch {
        scope: WatchScope,
        grant: WatchGrant,
        cursor: Cursor,
    },
}

#[derive(Serialize, Deserialize)]
struct Token {
    owner: Owner,
    position: Position,
}

pub(crate) struct Sealer(LessSafeKey);

impl Sealer {
    pub fn new() -> ApiResult<Self> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| ErrorCode::Internal)?;
        let key = UnboundKey::new(&CHACHA20_POLY1305, &bytes).map_err(|_| ErrorCode::Internal)?;
        Ok(Self(LessSafeKey::new(key)))
    }

    pub fn seal(&self, owner: Owner, position: Position) -> ApiResult<String> {
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(|_| ErrorCode::Internal)?;
        let mut payload =
            serde_json::to_vec(&Token { owner, position }).map_err(|_| ErrorCode::Internal)?;
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(b"canaveral/cursor/v1"),
                &mut payload,
            )
            .map_err(|_| ErrorCode::Internal)?;
        let mut bytes = nonce.to_vec();
        bytes.extend(payload);
        Ok(URL_SAFE_NO_PAD.encode(bytes))
    }

    pub fn open(&self, expected: Owner, encoded: &str) -> ApiResult<Position> {
        let expired = ApiError::from(ErrorCode::CursorExpired);
        if encoded.len() > 2048 {
            return Err(expired);
        }
        let mut bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| expired)?;
        let (nonce, payload) = bytes.split_at_mut_checked(12).ok_or(expired)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| expired)?;
        let payload = self
            .0
            .open_in_place(nonce, Aad::from(b"canaveral/cursor/v1"), payload)
            .map_err(|_| expired)?;
        let token: Token = serde_json::from_slice(payload).map_err(|_| expired)?;
        if token.owner != expected {
            return Err(expired);
        }
        Ok(token.position)
    }
}
