// Non-musl, non-MSVC: the dependency lives under the matching target cfg in
// Cargo.toml. musl is excluded conservatively (not among the crate's tested
// targets; background-thread support is disabled there). MSVC is upstream's own
// exclusion (untested target; its README shows the same `not(msvc)` gate).
// Enabling the feature on either is a no-op.
#[cfg(all(
    feature = "jemalloc",
    not(target_env = "msvc"),
    not(target_env = "musl")
))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> anyhow::Result<()> {
    doggy_dns_runtime::run()
}
