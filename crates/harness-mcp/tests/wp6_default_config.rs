//! WP6 unit tests for `McpConfig::default_wp6_servers` and `McpConfig::with_wp6_servers`.

use std::path::Path;

use harness_mcp::{McpConfig, TransportConfig};

#[test]
fn default_wp6_servers_resolve_relative_to_workspace_without_hardcoded_home_paths() {
    let workspace_root = Path::new("/workspace/project");
    let cfg = McpConfig::default_wp6_servers(workspace_root);
    cfg.validate()
        .expect("default WP6 MCP config must validate cleanly");

    let expected = [
        ("cad", "mcp-servers/cad", "vedix_mcp_cad.server"),
        ("eda", "mcp-servers/eda", "vedix_mcp_eda.server"),
        ("sw", "mcp-servers/sw", "vedix_mcp_sw.server"),
    ];

    assert_eq!(cfg.servers.len(), 3);
    for (name, rel_dir, module) in expected {
        let srv = cfg
            .servers
            .get(name)
            .unwrap_or_else(|| panic!("missing WP6 server `{name}`"));
        assert!(srv.auto_start);
        assert!(
            srv.kill_on_timeout,
            "`{name}` must set kill_on_timeout = true"
        );
        match &srv.transport {
            TransportConfig::Stdio {
                command,
                args,
                cwd,
                env,
                env_secrets,
            } => {
                let expected_dir = workspace_root.join(rel_dir);
                let expected_py = expected_dir.join(".venv").join("bin").join("python");
                assert_eq!(Path::new(command), expected_py.as_path());
                assert!(
                    !command.contains("/home/"),
                    "command `{command}` must not hardcode `/home/`"
                );
                assert_eq!(args, &vec!["-m".to_owned(), module.to_owned()]);
                assert_eq!(cwd.as_deref(), Some(expected_dir.as_path()));
                assert!(env.is_empty());
                assert!(env_secrets.is_empty());
            }
            TransportConfig::HttpSse { .. } => {
                panic!("WP6 server `{name}` must use stdio transport");
            }
        }
    }

    // Also verify `with_wp6_servers` preserves an already configured server entry.
    let mut existing = McpConfig::default();
    let custom_cad = cfg.servers["cad"].clone();
    existing.servers.insert("cad".to_owned(), custom_cad);
    let merged = existing.with_wp6_servers(Path::new("/other/workspace"));
    match &merged.servers["cad"].transport {
        TransportConfig::Stdio { command, .. } => {
            assert!(
                command.starts_with("/workspace/project/"),
                "pre-existing `cad` entry must not be overwritten"
            );
        }
        _ => panic!("expected stdio transport"),
    }
    match &merged.servers["eda"].transport {
        TransportConfig::Stdio { command, .. } => {
            assert!(command.starts_with("/other/workspace/"));
        }
        _ => panic!("expected stdio transport"),
    }
}
