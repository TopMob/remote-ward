use std::io::{self, Write};
use std::time::SystemTime;

pub enum Role {
    Client,
    Host,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn write_samples<T: serde::Serialize>(
    mut output: impl Write,
    samples: std::sync::mpsc::Receiver<T>,
) -> io::Result<()> {
    for sample in samples {
        serde_json::to_writer(&mut output, &sample)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
    Ok(())
}

pub fn start<T: serde::Serialize + Send + 'static>(
    role: Role,
) -> Option<std::sync::mpsc::SyncSender<T>> {
    let dir = std::path::PathBuf::from(std::env::var_os("REMOTE_WARD_BENCH_DIR")?);
    if !dir.is_absolute() {
        tracing::warn!("Benchmark directory must be absolute");
        return None;
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(4);
    let name = match role {
        Role::Client => "client",
        Role::Host => "host",
    };
    let path = dir.join(format!("{name}-{}.jsonl", now_ms()));
    match std::thread::Builder::new()
        .name("benchmark-writer".into())
        .spawn(move || {
            if let Err(error) = std::fs::File::create_new(path)
                .and_then(|file| write_samples(io::BufWriter::new(file), rx))
            {
                tracing::warn!(kind = ?error.kind(), "Benchmark recording stopped");
            }
        }) {
        Ok(_) => Some(tx),
        Err(_) => {
            tracing::warn!("Benchmark writer unavailable");
            None
        }
    }
}
