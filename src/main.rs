use clap::Parser;
use qalttab::args::Args;

fn main() -> anyhow::Result<()> {
    simple_logger::SimpleLogger::new()
        .with_level(log::LevelFilter::Info)
        .with_colors(true)
        .env()
        .init()?;
    let args: Args = Args::parse();

    qalttab::ui::run_ui_with_args(&args)
}
