pub mod client;
pub mod issues;
pub mod oauth;
pub mod pr_automation;
pub mod pull_requests;
pub mod sync;

/// Convert a timestamp from an octocrab model (chrono) without naming chrono.
pub(crate) fn timestamp_from<T>(time: T) -> at_time::Timestamp
where
    std::time::SystemTime: TryFrom<T>,
{
    // GitHub timestamps are always inside the SystemTime range; the epoch is a
    // harmless floor if a model ever carries one outside it.
    let system = std::time::SystemTime::try_from(time).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    at_time::Timestamp::from(system)
}
