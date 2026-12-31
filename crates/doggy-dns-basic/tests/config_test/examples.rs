use super::*;

/// The container image runs `doggy-dns` with no arguments, so it loads
/// `/app/config/doggy-dns.toml` — the baked copy of this file — before anything
/// else happens. It is the one config in the repository that has to work as
/// written: no environment variables set, no volumes mounted. The image smoke
/// test mounts its own config over that path, so nothing else checks it.
#[test]
fn container_default_config_loads_with_no_environment() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/deploy/container-default.toml"
    );
    let config = load_config(path)
        .expect("the container's baked config must load as shipped")
        .config;
    validate_config(&config).expect("the container's baked config must pass validation as shipped");
    assert!(
        config.plugins.iter().any(|plugin| plugin.enabled()
            && matches!(plugin.kind(), doggy_dns_basic::PluginKind::Forward)),
        "the baked config has to answer something, and `native` would loop back \
         to the resolver itself under hostNetwork"
    );
}

#[test]
fn centralized_authoritative_example_config_validates() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/deploy/authoritative/config.toml"
    );
    let raw =
        std::fs::read_to_string(path).expect("read the centralized authoritative example config");
    // The shipped file references the Deployment's environment; substitute a
    // literal DSN so this test needs no process environment.
    let raw = raw.replace(
        "${DOGGY_DB_URL}",
        "postgres://doggy_ro:secret@postgres.doggy-dns:5432/doggy",
    );
    assert!(
        !raw.contains("${"),
        "the example must not leave another placeholder after the DSN is substituted"
    );
    let config: DoggyDnsConfig =
        toml::from_str(&raw).expect("parse the centralized authoritative example");
    validate_config(&config).expect("the centralized authoritative example must validate");
    assert_eq!(config.plugins.len(), 1);
    assert_eq!(config.plugins[0].kind(), PluginKind::Sql);
    assert!(config.plugins[0].enabled());
    assert_eq!(config.plugins[0].zones(), ["example.com."]);
    let PluginConfig::Sql(sql) = &config.plugins[0] else {
        panic!("expected sql plugin");
    };
    assert_eq!(
        sql.any,
        Some(AnyPolicy::Minimal),
        "the public example opts into the minimal ANY explicitly"
    );
    assert!(!config.response.rotate_answers);
    assert_eq!(config.control.endpoints, ["healthz", "readyz"]);
}
