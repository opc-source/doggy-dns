//! Error shared by the runtime admin tools (`set_acl`, `set_rrl`).

/// Why a runtime admin call failed. `Invalid` is the caller's policy and maps
/// to `invalid_params`; `Internal` is the server refusing for its own reasons
/// and maps to `internal_error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminError {
    Invalid(String),
    Internal(String),
}

impl std::fmt::Display for AdminError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::Internal(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for AdminError {}
