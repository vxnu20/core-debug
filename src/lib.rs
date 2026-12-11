//! Zed extension that registers the `CoreDebug` debug adapter.
//!
//! The extension itself is tiny: it resolves tool paths (adapter, GDB, OpenOCD)
//! using the project's shell environment, fills in defaults, and tells Zed how to
//! launch `core-debug-adapter`, a native DAP server that drives OpenOCD + GDB/MI.

use std::fs;
use zed_extension_api::{
    self as zed, serde_json, serde_json::json, DebugAdapterBinary, DebugConfig, DebugRequest,
    DebugScenario, DebugTaskDefinition, StartDebuggingRequestArguments,
    StartDebuggingRequestArgumentsRequest, Worktree,
};

const ADAPTER_NAME: &str = "CoreDebug";
const ADAPTER_BINARY: &str = "core-debug-adapter";
const GITHUB_REPO: &str = "vxnu20/core-debug";
const GDB_CANDIDATES: &[&str] = &["arm-none-eabi-gdb", "gdb-multiarch", "gdb"];

#[derive(Default)]
struct CoreDebugExtension {
    /// Path of the downloaded adapter, so GitHub is checked once per Zed session
    /// rather than on every debug session.
    cached_adapter: Option<String>,
}

impl CoreDebugExtension {
    fn request_kind(config: &serde_json::Value) -> Result<StartDebuggingRequestArgumentsRequest, String> {
        match config.get("request").and_then(|r| r.as_str()) {
            Some("launch") => Ok(StartDebuggingRequestArgumentsRequest::Launch),
            Some("attach") => Ok(StartDebuggingRequestArgumentsRequest::Attach),
            Some(other) => Err(format!("Unknown request kind `{other}`: expected `launch` or `attach`")),
            None => Err("Missing `request` field: expected `launch` or `attach`".into()),
        }
    }

    /// Adapter lookup order: the `dap.CoreDebug.binary` setting, then PATH
    /// (handy for adapter development), then a download from GitHub Releases.
    fn find_adapter(
        &mut self,
        user_path: Option<String>,
        worktree: &Worktree,
    ) -> Result<String, String> {
        if let Some(path) = user_path {
            return Ok(path);
        }
        if let Some(path) = worktree.which(ADAPTER_BINARY) {
            return Ok(path);
        }
        if let Some(path) = &self.cached_adapter {
            if fs::metadata(path).is_ok_and(|m| m.is_file()) {
                return Ok(path.clone());
            }
        }
        let path = match Self::download_adapter() {
            Ok(path) => path,
            // Offline or rate-limited: fall back to any previously downloaded version.
            Err(err) => Self::existing_download().ok_or_else(|| {
                format!(
                    "Could not download `{ADAPTER_BINARY}`: {err}. Install it manually from \
                     https://github.com/{GITHUB_REPO}/releases and put it on PATH, or set \
                     `dap.{ADAPTER_NAME}.binary` in your Zed settings."
                )
            })?,
        };
        self.cached_adapter = Some(path.clone());
        Ok(path)
    }

    fn binary_name() -> String {
        match zed::current_platform().0 {
            zed::Os::Windows => format!("{ADAPTER_BINARY}.exe"),
            _ => ADAPTER_BINARY.to_string(),
        }
    }

    fn download_adapter() -> Result<String, String> {
        let release = zed::latest_github_release(
            GITHUB_REPO,
            zed::GithubReleaseOptions {
                require_assets: true,
                pre_release: false,
            },
        )?;

        let (os, arch) = zed::current_platform();
        let target = match (os, arch) {
            (zed::Os::Mac, zed::Architecture::Aarch64) => "aarch64-apple-darwin",
            (zed::Os::Mac, zed::Architecture::X8664) => "x86_64-apple-darwin",
            (zed::Os::Linux, zed::Architecture::Aarch64) => "aarch64-unknown-linux-gnu",
            (zed::Os::Linux, zed::Architecture::X8664) => "x86_64-unknown-linux-gnu",
            (zed::Os::Windows, zed::Architecture::X8664) => "x86_64-pc-windows-msvc",
            _ => return Err("no prebuilt adapter for this platform".into()),
        };
        let (extension, file_type) = match os {
            zed::Os::Windows => ("zip", zed::DownloadedFileType::Zip),
            _ => ("tar.gz", zed::DownloadedFileType::GzipTar),
        };
        let asset_name = format!("{ADAPTER_BINARY}-{target}.{extension}");
        let asset = release
            .assets
            .iter()
            .find(|a| a.name == asset_name)
            .ok_or_else(|| format!("release {} has no asset named {asset_name}", release.version))?;

        let version_dir = format!("{ADAPTER_BINARY}-{}", release.version);
        let binary = format!("{version_dir}/{}", Self::binary_name());
        if !fs::metadata(&binary).is_ok_and(|m| m.is_file()) {
            zed::download_file(&asset.download_url, &version_dir, file_type)
                .map_err(|e| format!("download failed: {e}"))?;
            zed::make_file_executable(&binary)?;

            // Remove older versions.
            if let Ok(entries) = fs::read_dir(".") {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with(&format!("{ADAPTER_BINARY}-")) && name != version_dir {
                        fs::remove_dir_all(entry.path()).ok();
                    }
                }
            }
        }
        Self::absolute(&binary)
    }

    /// The newest adapter already present in the extension's work directory.
    fn existing_download() -> Option<String> {
        let mut dirs: Vec<String> = fs::read_dir(".")
            .ok()?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&format!("{ADAPTER_BINARY}-")))
            .collect();
        dirs.sort();
        dirs.iter().rev().find_map(|dir| {
            let binary = format!("{dir}/{}", Self::binary_name());
            fs::metadata(&binary)
                .is_ok_and(|m| m.is_file())
                .then(|| Self::absolute(&binary).ok())
                .flatten()
        })
    }

    /// Downloads land in the extension's work directory; Zed needs a full path.
    fn absolute(relative: &str) -> Result<String, String> {
        std::env::current_dir()
            .map(|dir| dir.join(relative).to_string_lossy().into_owned())
            .map_err(|e| format!("could not resolve extension directory: {e}"))
    }
}

impl zed::Extension for CoreDebugExtension {
    fn new() -> Self {
        Self::default()
    }

    fn get_dap_binary(
        &mut self,
        adapter_name: String,
        config: DebugTaskDefinition,
        user_provided_debug_adapter_path: Option<String>,
        worktree: &Worktree,
    ) -> Result<DebugAdapterBinary, String> {
        if adapter_name != ADAPTER_NAME {
            return Err(format!("Unknown debug adapter `{adapter_name}`"));
        }

        let mut cfg: serde_json::Value = serde_json::from_str(&config.config)
            .map_err(|e| format!("Invalid debug configuration: {e}"))?;
        let request = Self::request_kind(&cfg)?;
        let obj = cfg
            .as_object_mut()
            .ok_or("Debug configuration must be a JSON object")?;

        // Fill defaults using the project's shell environment. Zed is often started
        // from the Dock with a minimal PATH, so resolving here is more reliable than
        // letting the adapter search on its own.
        let root = worktree.root_path();
        obj.entry("cwd").or_insert_with(|| json!(root));

        if !obj.contains_key("gdbPath") {
            let gdb = GDB_CANDIDATES
                .iter()
                .find_map(|name| worktree.which(name))
                .ok_or("Could not find a GDB (tried arm-none-eabi-gdb, gdb-multiarch, gdb). Set `gdbPath`.")?;
            obj.insert("gdbPath".into(), json!(gdb));
        }

        let servertype = obj
            .get("servertype")
            .and_then(|s| s.as_str())
            .unwrap_or("openocd")
            .to_string();
        if servertype == "openocd" && !obj.contains_key("serverpath") {
            if let Some(openocd) = worktree.which("openocd") {
                obj.insert("serverpath".into(), json!(openocd));
            }
        }

        Ok(DebugAdapterBinary {
            command: Some(self.find_adapter(user_provided_debug_adapter_path, worktree)?),
            arguments: vec![],
            envs: worktree.shell_env(),
            cwd: Some(root),
            connection: None,
            request_args: StartDebuggingRequestArguments {
                configuration: cfg.to_string(),
                request,
            },
        })
    }

    fn dap_request_kind(
        &mut self,
        _adapter_name: String,
        config: serde_json::Value,
    ) -> Result<StartDebuggingRequestArgumentsRequest, String> {
        Self::request_kind(&config)
    }

    fn dap_config_to_scenario(&mut self, config: DebugConfig) -> Result<DebugScenario, String> {
        match config.request {
            DebugRequest::Launch(launch) => {
                let mut cfg = json!({
                    "request": "launch",
                    "executable": launch.program,
                    "servertype": "openocd",
                    "configFiles": [],
                });
                if let Some(cwd) = launch.cwd {
                    cfg["cwd"] = json!(cwd);
                }
                if config.stop_on_entry == Some(true) {
                    cfg["breakAfterReset"] = json!(true);
                }
                Ok(DebugScenario {
                    label: config.label,
                    adapter: config.adapter,
                    build: None,
                    config: cfg.to_string(),
                    tcp_connection: None,
                })
            }
            DebugRequest::Attach(_) => Err(
                "CoreDebug attaches to a target through a GDB server, not a process ID. \
                 Add an `attach` configuration to .zed/debug.json instead."
                    .into(),
            ),
        }
    }
}

zed::register_extension!(CoreDebugExtension);
