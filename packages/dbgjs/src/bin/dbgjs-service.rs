#![cfg_attr(windows, windows_subsystem = "windows")]

use std::env;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::path::PathBuf;

use dbgjs::api::service_api::service_description;
use dbgjs::connection::transport::local_rpc::{
    LINKRPC_TOKEN_ENV, ServeOptions, default_hub_state_file, default_service_directory,
    default_state_file, ensure_service, is_listen_endpoint, persistent_state_file,
    seed_contexts_file, serve, serve_local, split_endpoint_token, write_startup_error,
};
use dbgjs::connection::transport::service_discovery::{check_startup_policy, list_services};
use fs2::FileExt;

const USAGE: &str = "usage: dbgjs-service [--endpoint <uri> | --stdio | --hub] [--service-id <id>] [--state-file <path>]
       dbgjs-service --ensure [--refuse-incompatible] [--state-file <path>]
       dbgjs-service --list | --contract-fingerprint

Without a mode, serves the per-user local daemon on a private named pipe or Unix socket and
records its endpoint URI and token in the contract-scoped endpoint file.

  --endpoint <uri>   serve on a LinkRPC endpoint; all peers share one debugger service:
                       stdio:                    stdin/stdout
                       unix:/path | npipe://./pipe/name | ws://host:port/path
                                                 dial a hub and claim its granted namespace
                       listen:unix:/path.sock | listen:npipe://./pipe/name | listen:ws://host:port/path
                                                 accept peers presenting the token
                                                 (LINKRPC_TOKEN or ?token=, required)
                     Anyone holding a listener's token can run code on this machine. Use plain
                     ws: only on loopback, a private network, or behind TLS termination.
  --stdio            same as --endpoint stdio:, with isolated temporary state
  --hub              same as --endpoint \"$LINKRPC_ENDPOINT\", with hub contexts
                     (service.hub.contexts.json)
  --service-id <id>  dialing: claim this descendant of the hub's granted namespace;
                     otherwise: also mount the service under this id
  --state-file <p>   listening: publish the endpoint file here; contexts persist next to it";

fn main() {
    let options = match Options::parse(env::args_os().skip(1)) {
        Ok(options) => options,
        Err(error) => exit_with(&error),
    };
    // Take a listener's token out of the environment before any thread starts, so processes
    // this service launches (debuggees, browsers) never inherit it.
    let listen_token = options
        .endpoint
        .as_deref()
        .filter(|endpoint| is_listen_endpoint(endpoint))
        .and_then(|endpoint| {
            let token = split_endpoint_token(endpoint)
                .1
                .or_else(|| env::var(LINKRPC_TOKEN_ENV).ok())
                .or_else(|| env::var("HUBRPC_TOKEN").ok());
            // SAFETY: single-threaded; the Tokio runtime has not started yet.
            unsafe {
                env::remove_var(LINKRPC_TOKEN_ENV);
                env::remove_var("HUBRPC_TOKEN");
            }
            token.filter(|token| !token.is_empty())
        });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|error| exit_with(&error.to_string()));
    if let Err(error) = runtime.block_on(run(options, listen_token)) {
        exit_with(&error.to_string());
    }
}

fn exit_with(error: &str) -> ! {
    eprintln!("dbgjs-service: {error}");
    std::process::exit(1);
}

#[derive(Default)]
struct Options {
    endpoint: Option<String>,
    stdio: bool,
    hub: bool,
    ensure: bool,
    list: bool,
    fingerprint: bool,
    refuse_incompatible: bool,
    expected_contract: Option<String>,
    registry_directory: Option<PathBuf>,
    service_id: Option<String>,
    state_file: Option<PathBuf>,
}

impl Options {
    fn parse(mut arguments: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let mut options = Options::default();
        let value = |option: &str, arguments: &mut dyn Iterator<Item = OsString>| {
            arguments
                .next()
                .and_then(|value| value.into_string().ok())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{option} requires a UTF-8 value"))
        };
        while let Some(argument) = arguments.next() {
            let argument = argument
                .into_string()
                .map_err(|argument| format!("unknown argument: {}", argument.to_string_lossy()))?;
            let flag = match argument.as_str() {
                "--stdio" => &mut options.stdio,
                "--hub" => &mut options.hub,
                "--ensure" => &mut options.ensure,
                "--list" => &mut options.list,
                "--contract-fingerprint" => &mut options.fingerprint,
                "--refuse-incompatible" => &mut options.refuse_incompatible,
                "--endpoint" => {
                    let endpoint = value(&argument, &mut arguments)?;
                    set_once(&mut options.endpoint, endpoint, &argument)?;
                    continue;
                }
                "--service-id" => {
                    let service_id = value(&argument, &mut arguments)?;
                    set_once(&mut options.service_id, service_id, &argument)?;
                    continue;
                }
                "--state-file" => {
                    let path = PathBuf::from(value(&argument, &mut arguments)?);
                    set_once(&mut options.state_file, path, &argument)?;
                    continue;
                }
                "--expected-contract" => {
                    options.expected_contract = Some(value(&argument, &mut arguments)?);
                    continue;
                }
                "--registry-directory" => {
                    options.registry_directory = Some(value(&argument, &mut arguments)?.into());
                    continue;
                }
                "--help" | "-h" => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                _ => return Err(format!("unknown argument: {argument}\n{USAGE}")),
            };
            if *flag {
                return Err(format!("{argument} may only be specified once"));
            }
            *flag = true;
        }
        options.validate()?;
        Ok(options)
    }

    fn serves_endpoint(&self) -> bool {
        self.stdio || self.hub || self.endpoint.is_some()
    }

    fn validate(&self) -> Result<(), String> {
        let modes = [self.stdio, self.hub, self.endpoint.is_some()];
        if modes.into_iter().filter(|mode| *mode).count() > 1 {
            return Err("--endpoint, --stdio and --hub are mutually exclusive".into());
        }
        let discovery = self.ensure
            || self.list
            || self.refuse_incompatible
            || self.expected_contract.is_some()
            || self.registry_directory.is_some();
        if self.fingerprint
            && (discovery
                || self.serves_endpoint()
                || self.state_file.is_some()
                || self.service_id.is_some())
        {
            return Err("--contract-fingerprint cannot be combined with other options".into());
        }
        if self.serves_endpoint() && discovery {
            return Err(
                "--endpoint, --stdio and --hub cannot be combined with --ensure, --list or discovery options"
                    .into(),
            );
        }
        if self.service_id.is_some() && !self.serves_endpoint() {
            return Err("--service-id requires --endpoint, --stdio or --hub".into());
        }
        if self.stdio && self.state_file.is_some() {
            return Err(
                "--stdio runs an isolated service and cannot be combined with --state-file".into(),
            );
        }
        if self.list && (self.ensure || self.refuse_incompatible) {
            return Err("--list cannot be combined with --ensure or --refuse-incompatible".into());
        }
        if self.refuse_incompatible && !self.ensure {
            return Err("--refuse-incompatible requires --ensure".into());
        }
        Ok(())
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T, option: &str) -> Result<(), String> {
    if slot.replace(value).is_some() {
        return Err(format!("{option} may only be specified once"));
    }
    Ok(())
}

async fn run(
    options: Options,
    listen_token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let description = service_description();
    if options.fingerprint {
        println!("{}", description.contract_fingerprint);
        return Ok(());
    }
    let stdio = options.stdio
        || options
            .endpoint
            .as_deref()
            .is_some_and(|endpoint| endpoint == "stdio" || endpoint.starts_with("stdio:"));
    if stdio {
        let state_directory = tempfile::Builder::new().prefix("dbgjs-stdio-").tempdir()?;
        serve(ServeOptions {
            endpoint: Some("stdio:".into()),
            token: None,
            service_id: options.service_id,
            contexts_file: state_directory.path().join("contexts.json"),
            endpoint_file: None,
        })
        .await?;
        state_directory.close()?;
        // Tokio's blocking stdin read cannot be cancelled when shutdown arrives before EOF.
        // State and runtimes have been cleaned up before leaving the child process.
        std::process::exit(0);
    }
    if options.hub || options.endpoint.is_some() {
        let listens = options.endpoint.as_deref().is_some_and(is_listen_endpoint);
        // Hub contexts stay apart from the local daemon's. A listener records its endpoint only
        // where `--state-file` asks for it.
        let endpoint_file = options.state_file.clone().filter(|_| listens);
        let contexts_file = match &options.state_file {
            Some(state_file) => persistent_state_file(state_file),
            None if listens => persistent_state_file(
                &default_service_directory().join("service.listen.json"),
            ),
            None => persistent_state_file(&default_hub_state_file()),
        };
        seed_contexts_file(&contexts_file)?;
        let result = serve(ServeOptions {
            endpoint: options.endpoint,
            token: listen_token,
            service_id: options.service_id,
            contexts_file,
            endpoint_file: endpoint_file.clone(),
        })
        .await;
        if let (Err(error), Some(endpoint_file)) = (&result, &endpoint_file) {
            let _ = write_startup_error(endpoint_file, &error.to_string());
        }
        return Ok(result?);
    }

    let registry_directory = options
        .registry_directory
        .unwrap_or_else(default_service_directory);
    if options.list {
        let services = list_services(
            &registry_directory,
            options.state_file.as_deref(),
            options
                .expected_contract
                .as_deref()
                .unwrap_or(&description.contract_fingerprint),
        )
        .await?;
        println!("{}", serde_json::to_string_pretty(&services)?);
        return Ok(());
    }
    if let Some(expected) = options.expected_contract
        && expected != description.contract_fingerprint
    {
        return Err(format!("dbgjs-service has contract {}, client expects {expected}; rebuild or update the service binary",
            description.contract_fingerprint).into());
    }
    let state_file = options.state_file.unwrap_or_else(default_state_file);

    if options.ensure {
        // Serialize discovery and automatic startup across contract namespaces.
        let _registry_lock = if options.refuse_incompatible {
            std::fs::create_dir_all(&registry_directory)?;
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(registry_directory.join("service-startup.lock"))?;
            lock.try_lock_exclusive().map_err(|error| {
                format!("Cannot acquire service discovery startup lock: {error}")
            })?;
            let services = list_services(
                &registry_directory,
                Some(&state_file),
                &description.contract_fingerprint,
            )
            .await?;
            check_startup_policy(&services, &state_file, true)?;
            Some(lock)
        } else {
            None
        };
        ensure_service(&state_file).await?;
        return Ok(());
    }

    if let Err(error) = serve_local(&state_file).await {
        let _ = write_startup_error(&state_file, &error.to_string());
        return Err(error.into());
    }
    Ok(())
}
