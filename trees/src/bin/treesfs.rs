use std::io;
use std::path::PathBuf;

use clap::Parser;
use trees::primitives::fs::TreesFS;

#[derive(Parser)]
struct Cli {
    store: PathBuf,
    mountpoint: PathBuf,
}

fn main() -> io::Result<()> {
    let cli = Cli::parse();
    let _session = TreesFS::new(&cli.store)?.mount(&cli.mountpoint)?;
    loop {
        std::thread::park();
    }
}
