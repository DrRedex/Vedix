//! SQLite WAL repository layer, BLAKE3 Content-Addressed Store (CAS), Decision Ledger queries,
//! and atomic iteration branching for the local desktop engineering harness.

pub mod cas;
pub mod error;
pub mod ledger;
pub mod orchestrator_port;
pub mod params;
mod rows;
pub mod store;

pub use cas::{CasBlobRecord, CasStore, StoredCasObject};
pub use error::{StoreError, StoreResult};
pub use params::{NewArtifactBytes, NewCasArtifact, NewDecision, NewMessage, NewVerification};
pub use store::HarnessStore;
