use std::error::Error;

use termibble::cli::{ParsedCli, ResolvedConfig, load_config_file};

fn main() -> Result<(), Box<dyn Error>> {
    let parsed = ParsedCli::parse();
    let file_config = match parsed.cli.config.as_deref() {
        Some(path) => Some(load_config_file(path)?),
        None => None,
    };

    let _resolved = ResolvedConfig::resolve(&parsed.cli, &parsed.overrides, file_config.as_ref());
    Ok(())
}
