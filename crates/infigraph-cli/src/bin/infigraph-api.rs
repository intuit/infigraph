use anyhow::Result;
use clap::Parser as _;
use infigraph_core::multi::{api, Registry};
#[derive(clap::Parser)]
struct Args {
    group: String,
    /// Show incoming calls to this repo-qualified handler.
    #[arg(long, conflicts_with = "callees")]
    callers: Option<String>,
    /// Show outgoing calls from this repo-qualified function.
    #[arg(long)]
    callees: Option<String>,
}
fn main() -> Result<()> {
    let args = Args::parse();
    let registry = Registry::load()?;
    let name = registry.resolve_group_key(&args.group);
    let g = api::analyze(&registry, &name)?;
    if args.callers.is_some() || args.callees.is_some() {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &g.filtered(args.callers.as_deref(), args.callees.as_deref())
            )?
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&g)?);
    }
    Ok(())
}
