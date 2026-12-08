use std::{env, path::Path, str::FromStr, thread};

use actix_web::{web, App, HttpServer};
use anyhow::{anyhow, ensure, Context, Result};
use solana_pubkey::Pubkey;
use tokio::sync::mpsc;

use crate::{frontend::Frontend, rollupdb::RollupDB, sequencer::Sequencer, settle::Settlement};

mod frontend;
mod rollupdb;
mod sequencer;
mod settle;

#[actix_web::main]
async fn main() -> Result<()> {
    env_logger::init_from_env(env_logger::Env::new().default_filter_or("info"));
    let genesis = env::var("ROLLUP_GENESIS").ok();
    let cluster_url = env::var("ROLLUP_CLUSTER_URL").ok();
    let settlement_program = env::var("ROLLUP_SETTLEMENT_PROGRAM").ok();
    let settlement_authority = env::var("ROLLUP_SETTLEMENT_AUTHORITY").ok();
    ensure!(
        genesis.is_some() || cluster_url.is_some(),
        "set ROLLUP_GENESIS to a genesis JSON file, ROLLUP_CLUSTER_URL to a Solana RPC URL \
         to pull accounts from, or both"
    );
    ensure!(
        settlement_program.is_none() == settlement_authority.is_none(),
        "set both ROLLUP_SETTLEMENT_PROGRAM and ROLLUP_SETTLEMENT_AUTHORITY, or neither"
    );
    ensure!(
        !(genesis.is_some() && settlement_program.is_some()),
        "ROLLUP_GENESIS and settlement cannot be used together: genesis balances are not backed"
    );
    let bind = env::var("ROLLUP_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into());

    let settlement = match (settlement_program, settlement_authority) {
        (Some(program), Some(authority)) => {
            let cluster_url = cluster_url
                .as_deref()
                .ok_or_else(|| anyhow!("settlement requires ROLLUP_CLUSTER_URL"))?
                .to_string();
            let program_id = Pubkey::from_str(&program)
                .map_err(|_| anyhow!("invalid ROLLUP_SETTLEMENT_PROGRAM"))?;
            let authority_path = authority.clone();
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let result = Settlement::new(&cluster_url, program_id, Path::new(&authority_path));
                let _ = sender.send(result);
            });
            let settlement = receiver
                .recv()
                .map_err(|_| anyhow!("settlement init thread panicked"))??;
            Some(settlement)
        }
        _ => None,
    };
    let settlement_info = settlement.as_ref().map(Settlement::info);

    let mut db = RollupDB::new(cluster_url.as_deref(), settlement);
    if let Some(genesis) = &genesis {
        db.load_genesis(Path::new(genesis))?;
    }
    let sequencer = Sequencer::new(db)?;
    let (sender, receiver) = mpsc::channel(128);
    let frontend = web::Data::new(Frontend {
        sequencer: sender,
        settlement: settlement_info.clone(),
    });
    let server = HttpServer::new(move || {
        App::new()
            .app_data(frontend.clone())
            .app_data(web::JsonConfig::default().limit(32 * 1024))
            .route("/", web::get().to(frontend::health))
            .route(
                "/get_latest_blockhash",
                web::get().to(frontend::get_latest_blockhash),
            )
            .route(
                "/get_account/{address}",
                web::get().to(frontend::get_account),
            )
            .route(
                "/get_transaction",
                web::post().to(frontend::get_transaction),
            )
            .route(
                "/submit_transaction",
                web::post().to(frontend::submit_transaction),
            )
            .route(
                "/settlement/commit",
                web::post().to(frontend::settlement_commit),
            )
            .route(
                "/settlement/exit",
                web::post().to(frontend::settlement_exit),
            )
    })
    .bind(&bind)
    .with_context(|| format!("binding HTTP server to {bind}"))?;
    // Agave: `BankingStage::spawn_internal_central`, starts the scheduler thread and
    // its worker threads. The rollup's one thread is both.
    // https://github.com/anza-xyz/agave/blob/v4.4.1/core/src/banking_stage.rs#L509
    let worker = thread::Builder::new()
        .name("sequencer".into())
        .spawn(move || sequencer.run(receiver))?;
    log::info!(
        "SOL-transfer demo listening at http://{bind}; in-memory state, accounts pulled from {}, \
         settlement {}",
        cluster_url.as_deref().unwrap_or("genesis only"),
        settlement_info
            .as_ref()
            .map(|info| format!("configured program {}", info.program))
            .unwrap_or_else(|| "not configured".into())
    );
    let result = server.run().await;
    worker
        .join()
        .map_err(|_| anyhow!("sequencer thread panicked"))?;
    result.context("HTTP server stopped with an error")
}
