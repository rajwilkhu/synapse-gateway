//! Proves `MemoryRegistrationStore` satisfies every `RegistrationStore`
//! guarantee by running it through the conformance suite. Every backend
//! (in-tree or third-party) is expected to have an equivalent test.
#![cfg(feature = "conformance")]

use std::sync::Arc;
use synapse_registration_store::conformance::run_conformance_suite;
use synapse_registration_store::memory::MemoryRegistrationStore;

// `multi_thread` with several worker threads is required, not cosmetic: the
// concurrent conformance case spawns real racers and relies on OS-thread
// parallelism (not just cooperative interleaving at await points) to
// exercise genuine contention against the store's locking.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn memory_store_passes_conformance() {
    run_conformance_suite(Arc::new(MemoryRegistrationStore::new())).await;
}
