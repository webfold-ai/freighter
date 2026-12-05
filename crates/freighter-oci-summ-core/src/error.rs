// SPDX-License-Identifier: Apache-2.0
// Lifted from summcr/summ summ-core at 1b1604b943e951e278477294b783d72d5707eec7; see UPSTREAM.md
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SummError {
    #[error("storage error: {0}")]
    Storage(String),
    #[error("not found")]
    NotFound,
    #[error("invalid data: {0}")]
    InvalidData(String),
    #[error("invalid digest: {0}")]
    InvalidDigest(String),
}

pub type Result<T> = std::result::Result<T, SummError>;
