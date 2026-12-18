//! Encrypted local credentials shared by model connections and MCP.
mod chatgpt;
mod vault;
pub use chatgpt::{Account, AuthError, Credential, RESOURCE, login};
pub use vault::{StorageError, Vault};
