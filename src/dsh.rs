//! DeepSeek Harness: not implemented yet.

use crate::common::Env;
use crate::usage::Parsed;
use std::path::PathBuf;

pub const PROVIDER: &str = "dsh";

pub fn roots(_env: &Env) -> Vec<PathBuf> {
    Vec::new()
}

pub fn parse(_roots: &[PathBuf]) -> Parsed {
    Parsed::default()
}
