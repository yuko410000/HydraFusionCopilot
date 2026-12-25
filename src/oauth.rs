//! Direct imports from openai/codex's Apache-2.0 login crate.
//! Its shared OAuth routines are crate-private. Mirror only their module
//! layout, keeping their original code and tests at the pinned revision.

#[path = "../upstream/codex/codex-rs/login/src/oauth/authorization.rs"]
mod authorization;
#[path = "../upstream/codex/codex-rs/login/src/oauth/client.rs"]
mod client;
#[path = "../upstream/codex/codex-rs/login/src/oauth/diagnostics.rs"]
mod diagnostics;
#[path = "../upstream/codex/codex-rs/login/src/oauth/error.rs"]
mod error;
#[path = "../upstream/codex/codex-rs/login/src/oauth/pkce.rs"]
mod pkce;

pub(crate) use authorization::{
    AuthorizationRequest, CallbackError, CallbackParameters, build_authorization_url, generate_state,
};
pub(crate) use client::{
    AuthorizationCodeGrant, OAuthClient, RefreshTokenGrant, TokenEncoding, TokenEndpoint,
};
pub(crate) use error::{ErrorBodyLimit, OAuthError, TokenRejection};
pub(crate) use pkce::{PkceCodes, generate_pkce};
