//! Writes the `declare_id!` for this build.
//!
//! The demo deploys a keypair generated on the developer's machine, so the
//! program address is not known when the source is checked in. `cargo xtask
//! settlement` passes the address in `SETTLEMENT_PROGRAM_ID`; a plain
//! `cargo test` or `cargo build-sbf` uses the placeholder below.

use std::{env, fs, path::PathBuf};

/// Anchor's usual example address. It is only the default for local builds.
const DEFAULT_PROGRAM_ID: &str = "Fg6PaFpoGXkYsidMpWTK6W2BeZ7FEfcYkg476zPFsLnS";

fn main() {
    println!("cargo:rerun-if-env-changed=SETTLEMENT_PROGRAM_ID");

    let program_id =
        env::var("SETTLEMENT_PROGRAM_ID").unwrap_or_else(|_| DEFAULT_PROGRAM_ID.to_owned());
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"));

    fs::write(
        out_dir.join("program_id.rs"),
        format!("anchor_lang::declare_id!(\"{program_id}\");\n"),
    )
    .expect("writing the generated program id");
}
