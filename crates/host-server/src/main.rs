mod service_worker;

use host_server::{HostConfig, RemoteWardHost};
use std::io::IsTerminal;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    host_server::init_dpi();
    if std::env::args_os()
        .nth(1)
        .is_some_and(|s| s == remote_ward_service::WORKER_FLAG)
    {
        let code = service_worker::run().await;
        if code != 0 {
            std::process::exit(code as i32);
        }
        return Ok(());
    }

    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info,host_server=debug".into()),
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    anyhow::ensure!(
        !remote_ward_service::service_status().owns_host(),
        "Хостом управляет служба RemoteWard. Сначала остановите её в службах Windows."
    );
    let mut config = HostConfig::standalone()?;
    config.file_transfer = std::env::var("REMOTE_WARD_FILES").as_deref() == Ok("1")
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal();
    if std::io::stderr().is_terminal() {
        eprintln!(
            "Токен доступа (не включайте в отчёты): {:016x}",
            config.auth_token
        );
    }
    let host = RemoteWardHost::new(config);
    if host.config().file_transfer {
        transfer_console(host.state())?;
    }

    host.run().await.map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

fn transfer_console(state: std::sync::Arc<host_server::ServerState>) -> std::io::Result<()> {
    use host_server::transfer::Phase;
    use std::sync::atomic::Ordering;
    eprintln!("Файлы · send <путь>, accept <номер> <папка>, cancel <номер>, status");
    let peer = move || {
        state
            .transfer
            .lock()
            .clone()
            .filter(|h| h.session_id == state.session_id.load(Ordering::Acquire))
    };
    let watch = peer.clone();
    tokio::spawn(async move {
        let mut last = None;
        loop {
            if let Some(h) = watch() {
                let v = h.view();
                if last != Some((h.session_id, v.id, v.phase)) {
                    if v.phase == Phase::Waiting {
                        eprintln!("Входящая передача №{} · {} Б · записей {}. Выберите папку командой accept либо откажите через cancel.",v.id,v.total,v.entries);
                    } else {
                        eprintln!("Файлы №{} · {:?}", v.id, v.phase);
                    }
                    last = Some((h.session_id, v.id, v.phase));
                }
            } else {
                last = None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
    });
    std::thread::Builder::new()
        .name("file-console".into())
        .spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                let Some(h) = peer() else {
                    eprintln!("Передача недоступна");
                    continue;
                };
                let v = h.view();
                let (action, args) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
                let (id, root) = args.split_once(' ').unwrap_or((args, ""));
                let current = id.parse::<u64>() == Ok(v.id);
                match action {
                    "status" => eprintln!(
                        "№{} · {:?} · {} из {} Б · {} Б/с",
                        v.id, v.phase, v.done, v.total, v.speed
                    ),
                    "send" if v.phase.available() && !args.is_empty() => {
                        h.send(args.trim_matches('"').into())
                    }
                    "accept" if v.phase == Phase::Waiting && current && !root.is_empty() => {
                        h.accept(v.id, root.trim_matches('"').into())
                    }
                    "cancel" if current => h.cancel(v.id),
                    _ => eprintln!("Проверьте команду и номер передачи"),
                }
            }
        })?;
    Ok(())
}
