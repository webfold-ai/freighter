#![cfg_attr(docsrs, feature(doc_cfg))]

use async_trait::async_trait;
use http::header::AUTHORIZATION;
use http::{HeaderMap, StatusCode};

#[cfg(feature = "yes-backend")]
#[cfg_attr(docsrs, doc(cfg(feature = "yes-backend")))]
pub mod yes_backend;

pub mod no_backend;

#[cfg(feature = "fs-backend")]
#[cfg_attr(docsrs, doc(cfg(feature = "fs-backend")))]
pub mod fs_backend;

#[cfg(feature = "fs-backend")]
mod base64_serde;

mod error;

#[cfg(feature = "cf-backend")]
mod cf_access;

#[cfg(feature = "cf-backend")]
#[cfg_attr(docsrs, doc(cfg(feature = "cf-backend")))]
pub mod cf_backend;

pub use error::*;

/// What an operation acts on. `Repository` names an OCI repository; `Catalog` is the registry as a whole (listing, the `/v2/` ping).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource<'a> {
    Crate(&'a str),
    Repository(&'a str),
    Catalog,
}

/// What the caller wants to do with a [`Resource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Pull,
    Push,
    Delete,
    List,
}

/// The key under which an OCI repository is recorded in a backend that stores ownership per crate name: a prefix no crate name can have
/// (crate names do not contain a colon).
#[must_use]
pub fn repository_key(name: &str) -> String {
    format!("oci:{name}")
}
use freighter_api_types::ownership::response::ListedOwner;

#[async_trait]
pub trait AuthProvider {
    type Config
    where
        Self: Sized;

    async fn healthcheck(&self) -> anyhow::Result<()>;

    /// Register a new user, returning a token if successful.
    async fn register(&self, username: &str) -> AuthResult<String>;

    /// If not, returns an HTML message why
    fn register_supported(&self) -> Result<(), &'static str> {
        Ok(())
    }

    /// List the owners of a crate.
    async fn list_owners(&self, token: &str, crate_name: &str) -> AuthResult<Vec<ListedOwner>>;
    /// Add a new owner to a crate.
    async fn add_owners(&self, token: &str, users: &[&str], crate_name: &str) -> AuthResult<()>;
    /// Remove an owner from a crate.
    async fn remove_owners(&self, token: &str, users: &[&str], crate_name: &str) -> AuthResult<()>;

    /// Verify that a user has permission to publish new versions of a crate.
    ///
    /// If the crate has never been published before to the registry, the user should be given
    /// ownership of the new crate.
    async fn publish(&self, token: &str, crate_name: &str) -> AuthResult<()>;

    /// Verify that a user has permission to yank or unyank versions of a crate.
    async fn auth_yank(&self, token: &str, crate_name: &str) -> AuthResult<()>;

    /// Verify that a user is allowed to look at the index entry for a given crate.
    ///
    /// This is currently only meaningful for registries which rely on experimental cargo features
    /// to auth any access to the registry.
    async fn auth_index_fetch(&self, token: &str, crate_name: &str) -> AuthResult<()> {
        let _ = (token, crate_name);
        Err(AuthError::Unimplemented)
    }

    /// Verify that a user is allowed to download a given crate.
    ///
    /// This is currently only meaningful for registries which rely on experimental cargo features
    /// to auth any access to the registry.
    async fn auth_crate_download(&self, token: &str, crate_name: &str) -> AuthResult<()> {
        let _ = (token, crate_name);
        Err(AuthError::Unimplemented)
    }

    /// Verify that a user is allowed to view the full index.
    ///
    /// This is used for both searching the index and listing all crates.
    ///
    /// This is currently only meaningful for registries which rely on experimental cargo features
    /// to auth any access to the registry.
    async fn auth_view_full_index(&self, token: &str) -> AuthResult<()> {
        let _ = token;
        Err(AuthError::Unimplemented)
    }

    /// Fetch of config.json. Called only if the server is configured to do so.
    async fn auth_config(&self, token: &str) -> AuthResult<()> {
        let _ = token;
        Err(AuthError::Unimplemented)
    }

    fn token_from_headers<'h>(&self, headers: &'h HeaderMap) -> Result<Option<&'h str>, StatusCode> {
        default_token_from_headers(headers)
    }

    /// One resource-based entry point for every surface (Cargo crates and OCI repositories).
    ///
    /// The default maps onto the methods above, so every backend supports it without change: pulling and listing need a valid credential
    /// (`auth_crate_download`), pushing is `publish` (which registers the owner of a new name where the backend does that), deleting is
    /// `auth_yank`. A repository is recorded under [`repository_key`] so it can never collide with a crate name.
    async fn authorize(&self, token: &str, resource: Resource<'_>, verb: Verb) -> AuthResult<()> {
        match (resource, verb) {
            (Resource::Crate(name), Verb::Push) => self.publish(token, name).await,
            (Resource::Crate(name), Verb::Delete) => self.auth_yank(token, name).await,
            (Resource::Repository(name), Verb::Push) => self.publish(token, &repository_key(name)).await,
            (Resource::Repository(name), Verb::Delete) => self.auth_yank(token, &repository_key(name)).await,
            (Resource::Crate(name), Verb::Pull | Verb::List) => self.auth_crate_download(token, name).await,
            (Resource::Repository(_) | Resource::Catalog, Verb::Pull | Verb::List) => self.auth_crate_download(token, "").await,
            (Resource::Catalog, Verb::Push | Verb::Delete) => Err(AuthError::Forbidden),
        }
    }
}

pub(crate) fn default_token_from_headers(headers: &HeaderMap) -> Result<Option<&str>, StatusCode> {
    match headers.get(AUTHORIZATION) {
        Some(auth) => auth.to_str().map_err(|_| StatusCode::BAD_REQUEST).map(Some),
        None => Ok(None),
    }
}
