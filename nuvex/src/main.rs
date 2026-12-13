use clap::Parser;
use nuvex::config::{self, Config};
use nuvex::vless_enc;

#[derive(Parser, Debug)]
#[command(
    name = "nuvex",
    version,
    about = "SOCKS5 and Xray VLESS Encryption proxy"
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// Path to the single YAML configuration.
    #[arg(short, long, global = true)]
    config: Option<std::path::PathBuf>,
    /// Parse and validate the configuration, then exit.
    #[arg(long, global = true)]
    check: bool,
}

#[derive(Parser, Debug)]
enum Command {
    /// Print share URIs for all configured VLESS ENC inbounds with client keys.
    Uri {
        #[arg(long, default_value = "server-address")]
        host: String,
    },
    /// Open the trilingual terminal manager.
    Tui {
        #[arg(short, long)]
        config: Option<std::path::PathBuf>,
    },
    /// Generate one VLESS ENC key pair and its share URI.
    Generate {
        #[arg(long, default_value = "mlkem768")]
        auth: String,
        #[arg(long, default_value = "xorpub")]
        appearance: String,
        #[arg(long, default_value = "600s")]
        ticket: String,
        #[arg(long, default_value = "0rtt")]
        rtt: String,
        #[arg(long, default_value = "")]
        server_padding: String,
        #[arg(long, default_value = "")]
        client_padding: String,
        #[arg(long, default_value = "server-address")]
        host: String,
        #[arg(long, default_value_t = 443)]
        port: u16,
        #[arg(long, default_value = "")]
        remark: String,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let raw: Vec<String> = std::env::args().collect();
    if raw.get(1).map(String::as_str) == Some("--child") {
        let path = raw.get(2).ok_or("--child requires a config path")?;
        let loaded = Config::load(std::path::Path::new(path))?;
        tracing_subscriber::fmt()
            .with_env_filter("debug")
            .with_target(false)
            .init();
        return run_runtime(loaded.runtime.worker_threads, async move {
            nuvex::serve(loaded)
                .await
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            Ok(())
        });
    }
    let args = Args::parse();
    if let Some(Command::Tui { config }) = &args.command {
        return nuvex::tui::run(config.clone()).map_err(|error| error.into());
    }
    if let Some(Command::Generate {
        auth,
        appearance,
        ticket,
        rtt,
        server_padding,
        client_padding,
        host,
        port,
        remark,
    }) = &args.command
    {
        let generated = vless_enc::generate_keys(
            auth,
            appearance,
            ticket,
            rtt,
            server_padding,
            client_padding,
        )?;
        let remark = if remark.is_empty() {
            port.to_string()
        } else {
            remark.clone()
        };
        println!("uuid={}", generated.uuid);
        println!("decryption={}", generated.decryption);
        println!("encryption={}", generated.encryption);
        println!(
            "uri={}",
            vless_enc::share_uri(
                &generated.uuid,
                host,
                *port,
                &generated.encryption,
                "tcp",
                &remark
            )
        );
        return Ok(());
    }
    let path = args.config.unwrap_or_else(config::default_path);
    let loaded = Config::load(&path)?;
    if let Some(Command::Uri { host }) = &args.command {
        for inbound in &loaded.inbounds {
            if let config::Inbound::VlessEnc(inbound) = inbound {
                let Some(encryption) = inbound.encryption.as_deref() else {
                    continue;
                };
                let host = if host == "server-address" {
                    inbound.share_host.as_deref().unwrap_or(host)
                } else {
                    host
                };
                let remark = inbound.remark.as_deref().unwrap_or(&inbound.tag);
                println!(
                    "{}",
                    vless_enc::share_uri(
                        &inbound.uuid,
                        host,
                        inbound.port,
                        encryption,
                        &inbound.network,
                        remark
                    )
                );
            }
        }
        return Ok(());
    }
    if args.check {
        println!("configuration is valid: {}", path.display());
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(&loaded.log.level))
        .with_target(false)
        .init();
    let workers = loaded.runtime.worker_threads;
    run_runtime(workers, async move {
        nuvex::serve(loaded)
            .await
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(())
    })
}

/// `workers == None` keeps Tokio's default thread count. Zero is rejected by
/// [`Config::validate`] before a runtime is built.
fn run_runtime(
    workers: Option<usize>,
    task: impl std::future::Future<Output = Result<(), std::io::Error>> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Some(workers) = workers {
        builder.worker_threads(workers);
    }
    let runtime = builder.build()?;
    runtime.block_on(task)?;
    Ok(())
}
