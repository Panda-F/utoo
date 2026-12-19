use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;
use tempfile::tempdir;

fn build_tgz(files: &[(&str, &str, u32)]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    {
        let mut tar = tar::Builder::new(&mut encoder);
        for (rel_path, content, mode) in files {
            let bytes = content.as_bytes();
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(*mode);
            header.set_cksum();
            tar.append_data(&mut header, format!("package/{rel_path}"), bytes)
                .unwrap();
        }
        tar.finish().unwrap();
    }
    encoder.flush().unwrap();
    encoder.finish().unwrap()
}

fn utoo_cmd(cwd: &Path, cache: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_utoo"));
    cmd.current_dir(cwd)
        .env("UTOO_CACHE_DIR", cache)
        .env("NO_UPDATE_NOTIFIER", "1")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost");
    cmd
}

#[test]
fn global_upgrade_preserves_previous_version_on_incompatible_transitive_dep() {
    let mut server = mockito::Server::new();
    let base_url = server.url();

    let tool_v1_tgz = build_tgz(&[
        (
            "package.json",
            &json!({
                "name": "tool",
                "version": "1.0.0",
                "bin": { "tool": "bin/tool.js" }
            })
            .to_string(),
            0o644,
        ),
        (
            "bin/tool.js",
            "#!/usr/bin/env node\nconsole.log('tool-1.0.0');\n",
            0o755,
        ),
    ]);
    let tool_v2_tgz = build_tgz(&[
        (
            "package.json",
            &json!({
                "name": "tool",
                "version": "2.0.0",
                "bin": { "tool": "bin/tool.js" },
                "dependencies": { "bad-native": "1.0.0" }
            })
            .to_string(),
            0o644,
        ),
        (
            "bin/tool.js",
            "#!/usr/bin/env node\nconsole.log('tool-2.0.0');\n",
            0o755,
        ),
    ]);
    let bad_native_tgz = build_tgz(&[(
        "package.json",
        &json!({
            "name": "bad-native",
            "version": "1.0.0",
            "os": ["never-matching-os"]
        })
        .to_string(),
        0o644,
    )]);

    let tool_v1_manifest = json!({
        "name": "tool",
        "version": "1.0.0",
        "bin": { "tool": "bin/tool.js" },
        "dist": { "tarball": format!("{base_url}/tool-1.0.0.tgz") }
    });
    let tool_v2_manifest = json!({
        "name": "tool",
        "version": "2.0.0",
        "bin": { "tool": "bin/tool.js" },
        "dependencies": { "bad-native": "1.0.0" },
        "dist": { "tarball": format!("{base_url}/tool-2.0.0.tgz") }
    });
    let bad_native_manifest = json!({
        "name": "bad-native",
        "version": "1.0.0",
        "os": ["never-matching-os"],
        "dist": { "tarball": format!("{base_url}/bad-native-1.0.0.tgz") }
    });

    let _m1 = server
        .mock("GET", "/tool")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "name": "tool",
                "dist-tags": { "latest": "2.0.0" },
                "versions": {
                    "1.0.0": tool_v1_manifest,
                    "2.0.0": tool_v2_manifest
                }
            })
            .to_string(),
        )
        .create();
    let _m2 = server
        .mock("GET", "/tool/1.0.0")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(tool_v1_manifest.to_string())
        .create();
    let _m3 = server
        .mock("GET", "/tool/2.0.0")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(tool_v2_manifest.to_string())
        .create();
    let _m4 = server
        .mock("GET", "/bad-native")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "name": "bad-native",
                "dist-tags": { "latest": "1.0.0" },
                "versions": { "1.0.0": bad_native_manifest }
            })
            .to_string(),
        )
        .create();
    let _m5 = server
        .mock("GET", "/bad-native/1.0.0")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(bad_native_manifest.to_string())
        .create();
    let _m6 = server
        .mock("GET", "/tool-1.0.0.tgz")
        .with_status(200)
        .with_body(tool_v1_tgz)
        .create();
    let _m7 = server
        .mock("GET", "/tool-2.0.0.tgz")
        .with_status(200)
        .with_body(tool_v2_tgz)
        .create();
    let _m8 = server
        .mock("GET", "/bad-native-1.0.0.tgz")
        .with_status(200)
        .with_body(bad_native_tgz)
        .create();

    let workdir = tempdir().unwrap();
    let prefix = tempdir().unwrap();
    let cache = tempdir().unwrap();

    // 1. Install compatible tool@1.0.0 globally into temporary --prefix.
    let v1_out = utoo_cmd(workdir.path(), cache.path())
        .args([
            "install",
            "-g",
            "tool@1.0.0",
            "--prefix",
            prefix.path().to_str().unwrap(),
            "--registry",
            &base_url,
            "--ignore-scripts",
        ])
        .output()
        .unwrap();
    assert!(
        v1_out.status.success(),
        "tool@1.0.0 install failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&v1_out.stdout),
        String::from_utf8_lossy(&v1_out.stderr)
    );

    let bin_path = if cfg!(windows) {
        prefix.path().join("tool")
    } else {
        prefix.path().join("bin").join("tool")
    };
    assert!(
        bin_path.exists(),
        "expected global bin at {}",
        bin_path.display()
    );

    let assert_tool_v1 = || {
        // Global bins are symlinks. Windows needs Node to run the linked JS file.
        let output = if cfg!(windows) {
            Command::new("node").arg(&bin_path).output()
        } else {
            Command::new(&bin_path).output()
        }
        .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "tool-1.0.0");
    };
    assert_tool_v1();

    // 2. Attempt upgrade to tool@2.0.0 whose required dependency is incompatible.
    let v2_out = utoo_cmd(workdir.path(), cache.path())
        .args([
            "install",
            "-g",
            "tool@2.0.0",
            "--prefix",
            prefix.path().to_str().unwrap(),
            "--registry",
            &base_url,
            "--ignore-scripts",
        ])
        .output()
        .unwrap();
    assert!(
        !v2_out.status.success(),
        "tool@2.0.0 upgrade should fail with EBADPLATFORM"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&v2_out.stdout),
        String::from_utf8_lossy(&v2_out.stderr)
    );
    assert!(combined.contains("EBADPLATFORM"), "got: {combined}");
    assert!(combined.contains("bad-native@1.0.0"), "got: {combined}");

    // 3. The previously installed tool@1.0.0 must still exist and run cleanly.
    assert_tool_v1();
}

#[test]
fn required_peer_with_optional_peer_consumer_still_rejects_incompatible_platform() {
    let mut server = mockito::Server::new();
    let base_url = server.url();

    let lib_tgz = build_tgz(&[(
        "package.json",
        &json!({
            "name": "lib",
            "version": "1.0.0",
            "peerDependencies": { "native": "*" },
            "peerDependenciesMeta": { "native": { "optional": true } }
        })
        .to_string(),
        0o644,
    )]);
    let native_tgz = build_tgz(&[(
        "package.json",
        &json!({
            "name": "native",
            "version": "1.0.0",
            "os": ["never-matching-os"]
        })
        .to_string(),
        0o644,
    )]);

    let lib_manifest = json!({
        "name": "lib",
        "version": "1.0.0",
        "peerDependencies": { "native": "*" },
        "peerDependenciesMeta": { "native": { "optional": true } },
        "dist": { "tarball": format!("{base_url}/lib-1.0.0.tgz") }
    });
    let native_manifest = json!({
        "name": "native",
        "version": "1.0.0",
        "os": ["never-matching-os"],
        "dist": { "tarball": format!("{base_url}/native-1.0.0.tgz") }
    });

    let _m1 = server
        .mock("GET", "/lib")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "name": "lib",
                "dist-tags": { "latest": "1.0.0" },
                "versions": { "1.0.0": lib_manifest }
            })
            .to_string(),
        )
        .create();
    let _m2 = server
        .mock("GET", "/lib/1.0.0")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(lib_manifest.to_string())
        .create();
    let _m3 = server
        .mock("GET", "/native")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "name": "native",
                "dist-tags": { "latest": "1.0.0" },
                "versions": { "1.0.0": native_manifest }
            })
            .to_string(),
        )
        .create();
    let _m4 = server
        .mock("GET", "/native/1.0.0")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(native_manifest.to_string())
        .create();
    let _m5 = server
        .mock("GET", "/lib-1.0.0.tgz")
        .with_status(200)
        .with_body(lib_tgz)
        .create();
    let _m6 = server
        .mock("GET", "/native-1.0.0.tgz")
        .with_status(200)
        .with_body(native_tgz)
        .create();

    let project = tempdir().unwrap();
    let cache = tempdir().unwrap();
    fs::write(
        project.path().join(".utoo.toml"),
        "[values]\nlegacy-peer-deps = \"false\"\n",
    )
    .unwrap();
    fs::write(
        project.path().join("package.json"),
        json!({
            "name": "root",
            "version": "1.0.0",
            "dependencies": { "lib": "1.0.0" },
            "peerDependencies": { "native": "*" }
        })
        .to_string(),
    )
    .unwrap();

    let output = utoo_cmd(project.path(), cache.path())
        .args(["install", "--registry", &base_url, "--ignore-scripts"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "install must reject required peer with EBADPLATFORM"
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(combined.contains("EBADPLATFORM"), "got: {combined}");
    assert!(combined.contains("native@1.0.0"), "got: {combined}");
}

#[test]
fn root_required_peer_with_workspace_dev_is_installed_with_omit_dev() {
    let mut server = mockito::Server::new();
    let base_url = server.url();

    let is_number_tgz = build_tgz(&[(
        "package.json",
        &json!({ "name": "is-number", "version": "7.0.0" }).to_string(),
        0o644,
    )]);
    let is_number_manifest = json!({
        "name": "is-number",
        "version": "7.0.0",
        "dist": {
            "tarball": format!("{base_url}/is-number-7.0.0.tgz")
        }
    });

    let _m1 = server
        .mock("GET", "/is-number")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "name": "is-number",
                "dist-tags": { "latest": "7.0.0" },
                "versions": { "7.0.0": is_number_manifest }
            })
            .to_string(),
        )
        .create();
    let _m2 = server
        .mock("GET", "/is-number/7.0.0")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(is_number_manifest.to_string())
        .create();
    let _m3 = server
        .mock("GET", "/is-number-7.0.0.tgz")
        .with_status(200)
        .with_body(is_number_tgz)
        .create();

    let project = tempdir().unwrap();
    let cache = tempdir().unwrap();
    fs::write(
        project.path().join(".utoo.toml"),
        "[values]\nlegacy-peer-deps = \"false\"\n",
    )
    .unwrap();
    fs::write(
        project.path().join("package.json"),
        json!({
            "name": "root",
            "version": "1.0.0",
            "private": true,
            "workspaces": ["packages/*"],
            "peerDependencies": { "is-number": "7.0.0" }
        })
        .to_string(),
    )
    .unwrap();
    let app_dir = project.path().join("packages/app");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(
        app_dir.join("package.json"),
        json!({
            "name": "app",
            "version": "1.0.0",
            "devDependencies": { "is-number": "7.0.0" }
        })
        .to_string(),
    )
    .unwrap();

    let output = utoo_cmd(project.path(), cache.path())
        .args([
            "install",
            "--omit=dev",
            "--registry",
            &base_url,
            "--ignore-scripts",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        project
            .path()
            .join("node_modules/is-number/package.json")
            .exists(),
        "required root peer must still be installed under --omit=dev"
    );
}

#[test]
fn same_manifest_optional_overrides_prod_dep_without_ebadplatform() {
    let mut server = mockito::Server::new();
    let base_url = server.url();

    let bad_manifest = json!({
        "name": "bad-native",
        "version": "1.0.0",
        "os": ["never-matching-os"],
        "dist": {
            "tarball": format!("{base_url}/bad-native-1.0.0.tgz")
        }
    });

    let _m1 = server
        .mock("GET", "/bad-native")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "name": "bad-native",
                "dist-tags": { "latest": "1.0.0" },
                "versions": { "1.0.0": bad_manifest }
            })
            .to_string(),
        )
        .create();
    let _m2 = server
        .mock("GET", "/bad-native/1.0.0")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(bad_manifest.to_string())
        .create();

    // 1. Same manifest declares both dependencies and optionalDependencies -> skipped.
    let project = tempdir().unwrap();
    let cache = tempdir().unwrap();
    fs::write(
        project.path().join("package.json"),
        json!({
            "name": "root",
            "version": "1.0.0",
            "dependencies": { "bad-native": "1.0.0" },
            "optionalDependencies": { "bad-native": "1.0.0" }
        })
        .to_string(),
    )
    .unwrap();

    let output = utoo_cmd(project.path(), cache.path())
        .args(["install", "--registry", &base_url, "--ignore-scripts"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "same-manifest optional override should skip bad-native: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!project.path().join("node_modules/bad-native").exists());

    // 2. When another workspace member requires bad-native in dependencies, EBADPLATFORM still triggers.
    let ws_project = tempdir().unwrap();
    fs::write(
        ws_project.path().join("package.json"),
        json!({
            "name": "root",
            "version": "1.0.0",
            "private": true,
            "workspaces": ["packages/*"],
            "dependencies": { "bad-native": "1.0.0" },
            "optionalDependencies": { "bad-native": "1.0.0" }
        })
        .to_string(),
    )
    .unwrap();
    let req_dir = ws_project.path().join("packages/consumer");
    fs::create_dir_all(&req_dir).unwrap();
    fs::write(
        req_dir.join("package.json"),
        json!({
            "name": "consumer",
            "version": "1.0.0",
            "dependencies": { "bad-native": "1.0.0" }
        })
        .to_string(),
    )
    .unwrap();

    let ws_output = utoo_cmd(ws_project.path(), cache.path())
        .args(["install", "--registry", &base_url, "--ignore-scripts"])
        .output()
        .unwrap();
    assert!(!ws_output.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&ws_output.stdout),
        String::from_utf8_lossy(&ws_output.stderr)
    );
    assert!(combined.contains("EBADPLATFORM"), "got: {combined}");
}

#[test]
fn dev_optional_rejects_on_default_install_and_skips_on_omit_dev() {
    let mut server = mockito::Server::new();
    let base_url = server.url();

    let bad_tarball = format!("{base_url}/bad-native-1.0.0.tgz");
    let bad_manifest = json!({
        "name": "bad-native",
        "version": "1.0.0",
        "os": ["never-matching-os"],
        "dist": {
            "tarball": &bad_tarball
        }
    });

    let _m1 = server
        .mock("GET", "/bad-native")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "name": "bad-native",
                "dist-tags": { "latest": "1.0.0" },
                "versions": { "1.0.0": bad_manifest }
            })
            .to_string(),
        )
        .create();
    let _m2 = server
        .mock("GET", "/bad-native/1.0.0")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(bad_manifest.to_string())
        .create();

    let setup_workspace = |dir: &std::path::Path, write_npm_lock: bool| {
        fs::write(
            dir.join("package.json"),
            json!({
                "name": "root",
                "version": "1.0.0",
                "private": true,
                "workspaces": ["packages/*"],
                "optionalDependencies": { "bad-native": "1.0.0" }
            })
            .to_string(),
        )
        .unwrap();
        let app_dir = dir.join("packages/app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("package.json"),
            json!({
                "name": "app",
                "version": "1.0.0",
                "devDependencies": { "bad-native": "1.0.0" }
            })
            .to_string(),
        )
        .unwrap();

        if write_npm_lock {
            fs::write(
                dir.join("package-lock.json"),
                json!({
                    "name": "root",
                    "version": "1.0.0",
                    "lockfileVersion": 3,
                    "requires": true,
                    "packages": {
                        "": {
                            "name": "root",
                            "version": "1.0.0",
                            "workspaces": ["packages/*"],
                            "optionalDependencies": { "bad-native": "1.0.0" }
                        },
                        "packages/app": {
                            "name": "app",
                            "version": "1.0.0",
                            "devDependencies": { "bad-native": "1.0.0" }
                        },
                        "node_modules/app": {
                            "resolved": "packages/app",
                            "link": true
                        },
                        "node_modules/bad-native": {
                            "version": "1.0.0",
                            "resolved": &bad_tarball,
                            "devOptional": true,
                            "os": ["never-matching-os"]
                        }
                    }
                })
                .to_string(),
            )
            .unwrap();
        }
    };

    let cache = tempdir().unwrap();

    for with_lock in [false, true] {
        // Default install: dev path is active, so EBADPLATFORM must trigger.
        let default_dir = tempdir().unwrap();
        setup_workspace(default_dir.path(), with_lock);
        let default_out = utoo_cmd(default_dir.path(), cache.path())
            .args(["install", "--registry", &base_url, "--ignore-scripts"])
            .output()
            .unwrap();
        assert!(
            !default_out.status.success(),
            "with_lock={with_lock}: default install must fail with EBADPLATFORM"
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&default_out.stdout),
            String::from_utf8_lossy(&default_out.stderr)
        );
        assert!(
            combined.contains("EBADPLATFORM"),
            "with_lock={with_lock}: {combined}"
        );

        // `--omit=dev`: only the optional path remains, so install succeeds and skips it.
        let prod_dir = tempdir().unwrap();
        setup_workspace(prod_dir.path(), with_lock);
        let prod_out = utoo_cmd(prod_dir.path(), cache.path())
            .args([
                "install",
                "--omit=dev",
                "--registry",
                &base_url,
                "--ignore-scripts",
            ])
            .output()
            .unwrap();
        assert!(
            prod_out.status.success(),
            "with_lock={with_lock}: --omit=dev should succeed: stdout={}, stderr={}",
            String::from_utf8_lossy(&prod_out.stdout),
            String::from_utf8_lossy(&prod_out.stderr)
        );
        assert!(!prod_dir.path().join("node_modules/bad-native").exists());
    }
}

#[test]
fn npm_two_entry_file_link_respects_omit_dev_and_reports_package_name() {
    let cache = tempdir().unwrap();

    // 1. `devDependencies.native = "file:./native"` with npm two-entry lockfile:
    //    `--omit=dev` must succeed without creating `node_modules/native`.
    let dev_project = tempdir().unwrap();
    fs::create_dir_all(dev_project.path().join("native")).unwrap();
    fs::write(
        dev_project.path().join("native/package.json"),
        json!({
            "name": "native",
            "version": "1.0.0",
            "os": ["never-matching-os"]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        dev_project.path().join("package.json"),
        json!({
            "name": "root",
            "version": "1.0.0",
            "devDependencies": { "native": "file:./native" }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        dev_project.path().join("package-lock.json"),
        json!({
            "name": "root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "root",
                    "version": "1.0.0",
                    "devDependencies": { "native": "file:./native" }
                },
                "native": {
                    "version": "1.0.0",
                    "dev": true,
                    "os": ["never-matching-os"]
                },
                "node_modules/native": {
                    "resolved": "native",
                    "link": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let omit_out = utoo_cmd(dev_project.path(), cache.path())
        .args(["install", "--omit=dev", "--ignore-scripts"])
        .output()
        .unwrap();
    assert!(
        omit_out.status.success(),
        "stdout={}, stderr={}",
        String::from_utf8_lossy(&omit_out.stdout),
        String::from_utf8_lossy(&omit_out.stderr)
    );
    assert!(!dev_project.path().join("node_modules/native").exists());

    // 2. `dependencies.native = "file:./native"` with npm two-entry lockfile:
    //    must reject with EBADPLATFORM naming `native@1.0.0` (not `unknown@1.0.0`).
    let req_project = tempdir().unwrap();
    fs::create_dir_all(req_project.path().join("native")).unwrap();
    fs::write(
        req_project.path().join("native/package.json"),
        json!({
            "name": "native",
            "version": "1.0.0",
            "os": ["never-matching-os"]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        req_project.path().join("package.json"),
        json!({
            "name": "root",
            "version": "1.0.0",
            "dependencies": { "native": "file:./native" }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        req_project.path().join("package-lock.json"),
        json!({
            "name": "root",
            "version": "1.0.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "root",
                    "version": "1.0.0",
                    "dependencies": { "native": "file:./native" }
                },
                "native": {
                    "version": "1.0.0",
                    "os": ["never-matching-os"]
                },
                "node_modules/native": {
                    "resolved": "native",
                    "link": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let req_out = utoo_cmd(req_project.path(), cache.path())
        .args(["install", "--ignore-scripts"])
        .output()
        .unwrap();
    assert!(!req_out.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&req_out.stdout),
        String::from_utf8_lossy(&req_out.stderr)
    );
    assert!(combined.contains("EBADPLATFORM"), "got: {combined}");
    assert!(combined.contains("native@1.0.0"), "got: {combined}");
    assert!(!combined.contains("unknown@1.0.0"), "got: {combined}");
}
