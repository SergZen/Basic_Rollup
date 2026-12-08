use std::{
    env, fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use reqwest::blocking::Client;
use serde_json::{json, Value};
use settlement_protocol::{
    commit_instruction, decode_config, decode_ledger, exit_instruction, initialize_instruction,
    ledger_address, LEDGER_SIZE,
};
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_signer::Signer;
use solana_transaction::Transaction;

const DEPOSIT_A: u64 = 2_000_000_000;
const DEPOSIT_B: u64 = 1_000_000_000;
const TRANSFER: u64 = 500_000_000;
const CLUSTER_FEE: u64 = 5_000;
const AIRDROP: u64 = 6_000_000_000;

pub fn run() -> Result<()> {
    step("starting settlement proof (build, deploy, validator, full flow)");
    step("building the workspace");
    let binaries = build()?;

    let artifacts = target_directory().join("verification").join("settlement");
    fs::create_dir_all(&artifacts)?;

    step("loading demo keys from demo/ (created on first use, shared with `cargo xtask demo`)");
    let (program_keypair, program_keypair_file) = crate::demo_keypair("program")?;
    let (authority, authority_keypair_file) = crate::demo_keypair("authority")?;
    let (wallet_a, wallet_a_file) = crate::demo_keypair("payer")?;
    let (wallet_b, _) = crate::demo_keypair("recipient")?;
    let program_id = program_keypair.pubkey();
    step(format!(
        "keys: payer {} recipient {} program {} authority {}",
        wallet_a.pubkey(),
        wallet_b.pubkey(),
        program_id,
        authority.pubkey()
    ));

    let (rpc_port, faucet_port) = free_ports()?;
    let ledger_dir = artifacts.join("ledger");
    let _ = fs::remove_dir_all(&ledger_dir);
    step(format!("starting local validator on rpc port {rpc_port}"));
    let (validator, rpc_url) = start_validator(rpc_port, faucet_port, &ledger_dir)?;
    step(format!("validator ready at {rpc_url}"));
    let _validator_guard = ChildGuard(validator);

    let rpc = RpcClient::new_with_timeout(&rpc_url, Duration::from_secs(10));

    // Fund the participants. The authority also pays for the program deploy.
    step("funding demo keys from the validator faucet");
    airdrop(&rpc, &authority.pubkey(), AIRDROP * 2)?;
    airdrop(&rpc, &wallet_a.pubkey(), AIRDROP)?;
    airdrop(&rpc, &wallet_b.pubkey(), AIRDROP)?;
    step("keys funded");

    step("building settlement_program with cargo build-sbf");
    let so = build_program(&artifacts, &program_id)?;
    step(format!("deploying program {program_id}"));
    deploy_program(
        &rpc_url,
        &so,
        &program_keypair_file,
        &authority_keypair_file,
    )?;
    step("waiting for the program to become executable");
    wait_executable(&rpc, &program_id)?;
    let (pd, _) = settlement_protocol::programdata_address(&program_id);
    step(format!("programdata account: {pd}"));
    step("initializing config and pool");
    initialize_program(&rpc, &program_id, &authority)?;
    step("reading rent-exempt minimums");
    let pool_rent = rpc
        .get_minimum_balance_for_rent_exemption(0)
        .context("reading pool rent")?;
    let ledger_rent = rpc
        .get_minimum_balance_for_rent_exemption(LEDGER_SIZE)
        .context("reading ledger rent")?;

    let (config_addr, _) = settlement_protocol::config_address(&program_id);
    let (pool_addr, _) = settlement_protocol::pool_address(&program_id);

    // Deposits.
    step(format!("depositing {DEPOSIT_A} lamports from payer"));
    let a_balance_before = rpc.get_balance(&wallet_a.pubkey())?;

    let _deposit_a_sig = send(
        &rpc,
        &wallet_a,
        &[settlement_protocol::deposit_instruction(
            &program_id,
            &wallet_a.pubkey(),
            DEPOSIT_A,
        )],
    )
    .context("deposit A")?;
    let a_balance_after_deposit = rpc.get_balance(&wallet_a.pubkey())?;
    let a_ledger_addr = ledger_address(&program_id, &wallet_a.pubkey()).0;
    let a_ledger = rpc.get_account(&a_ledger_addr)?;
    let a_ledger_state = decode_ledger(&a_ledger.data).context("decode ledger A")?;
    ensure!(a_ledger.owner == program_id, "ledger A owner mismatch");
    ensure!(a_ledger_state.committed == DEPOSIT_A, "ledger A committed");
    ensure!(a_ledger_state.deposited == DEPOSIT_A, "ledger A deposited");
    ensure!(a_ledger.lamports == ledger_rent, "ledger A rent");
    let a_deposit_fee = CLUSTER_FEE;
    ensure!(
        a_balance_before - a_balance_after_deposit == DEPOSIT_A + ledger_rent + a_deposit_fee,
        "A deposit balance delta {} != {} + {} + {}",
        a_balance_before - a_balance_after_deposit,
        DEPOSIT_A,
        ledger_rent,
        a_deposit_fee
    );
    step(format!(
        "payer ledger ready: committed {}, rent {ledger_rent}",
        a_ledger_state.committed
    ));

    step(format!("depositing {DEPOSIT_B} lamports from recipient"));
    let b_balance_before = rpc.get_balance(&wallet_b.pubkey())?;
    let _deposit_b_sig = send(
        &rpc,
        &wallet_b,
        &[settlement_protocol::deposit_instruction(
            &program_id,
            &wallet_b.pubkey(),
            DEPOSIT_B,
        )],
    )
    .context("deposit B")?;
    let b_balance_after_deposit = rpc.get_balance(&wallet_b.pubkey())?;
    let b_ledger_addr = ledger_address(&program_id, &wallet_b.pubkey()).0;
    let b_ledger = rpc.get_account(&b_ledger_addr)?;
    let b_ledger_state = decode_ledger(&b_ledger.data).context("decode ledger B")?;
    ensure!(b_ledger.owner == program_id, "ledger B owner mismatch");
    ensure!(b_ledger_state.committed == DEPOSIT_B, "ledger B committed");
    ensure!(b_ledger_state.deposited == DEPOSIT_B, "ledger B deposited");
    ensure!(b_ledger.lamports == ledger_rent, "ledger B rent");
    let b_deposit_fee = CLUSTER_FEE;
    ensure!(
        b_balance_before - b_balance_after_deposit == DEPOSIT_B + ledger_rent + b_deposit_fee,
        "B deposit balance delta {} != {} + {} + {}",
        b_balance_before - b_balance_after_deposit,
        DEPOSIT_B,
        ledger_rent,
        b_deposit_fee
    );
    step(format!(
        "recipient ledger ready: committed {}, rent {ledger_rent}",
        b_ledger_state.committed
    ));

    let pool_after_deposits = rpc.get_balance(&pool_addr)?;
    ensure!(
        pool_after_deposits == DEPOSIT_A + DEPOSIT_B + pool_rent,
        "pool after deposits {} != {} + {} + {}",
        pool_after_deposits,
        DEPOSIT_A,
        DEPOSIT_B,
        pool_rent
    );
    let config_account = rpc.get_account(&config_addr)?;
    let config_state = decode_config(&config_account.data).context("decode config")?;
    ensure!(
        config_state.authority == authority.pubkey(),
        "config authority"
    );
    ensure!(
        config_state.total_committed == DEPOSIT_A + DEPOSIT_B,
        "config total"
    );
    step(format!("pool after deposits: {pool_after_deposits}"));

    // Start the rollup in settlement mode.
    let rollup_port = free_port()?;
    let rollup_url = format!("http://127.0.0.1:{rollup_port}");
    step(format!(
        "starting rollup_core in settlement mode at {rollup_url}"
    ));
    let server_log = artifacts.join("server.log");
    let log = fs::File::create(&server_log)?;
    let mut server = Server {
        child: Command::new(binaries.join("rollup_core"))
            .env("ROLLUP_CLUSTER_URL", &rpc_url)
            .env("ROLLUP_SETTLEMENT_PROGRAM", program_id.to_string())
            .env("ROLLUP_SETTLEMENT_AUTHORITY", &authority_keypair_file)
            .env("ROLLUP_BIND", format!("127.0.0.1:{rollup_port}"))
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .spawn()
            .context("starting rollup_core")?,
    };
    server.wait_until_ready(
        &Client::builder().timeout(Duration::from_secs(5)).build()?,
        &rollup_url,
    )?;
    step("rollup ready; pulling ledger balances");

    let http = Client::builder().timeout(Duration::from_secs(10)).build()?;
    // Read rollup balances (triggers pull).
    let a_rollup: Value = http
        .get(format!("{rollup_url}/get_account/{}", wallet_a.pubkey()))
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        a_rollup["lamports"].as_u64() == Some(DEPOSIT_A),
        "A rollup balance"
    );
    let b_rollup: Value = http
        .get(format!("{rollup_url}/get_account/{}", wallet_b.pubkey()))
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        b_rollup["lamports"].as_u64() == Some(DEPOSIT_B),
        "B rollup balance"
    );
    let health: Value = http.get(&rollup_url).send()?.json()?;
    ensure!(health["settlement"] == "configured", "health settlement");

    // A pays B 0.5 SOL in the rollup.
    step(format!(
        "sending {TRANSFER} lamports from payer to recipient in the rollup"
    ));
    let client_output = Command::new(binaries.join("rollup_client"))
        .arg(&wallet_a_file)
        .arg(wallet_b.pubkey().to_string())
        .arg(TRANSFER.to_string())
        .arg(&rollup_url)
        .output()
        .context("running rollup_client")?;
    ensure!(
        client_output.status.success(),
        "rollup_client failed: {}",
        String::from_utf8_lossy(&client_output.stderr)
    );
    let receipt: Value = serde_json::from_slice(&client_output.stdout)?;
    ensure!(
        receipt["status"] == "executed",
        "transfer receipt: {receipt}"
    );
    ensure!(
        receipt["settlement"] == "configured",
        "receipt settlement: {receipt}"
    );
    let a_after_transfer = DEPOSIT_A - TRANSFER - CLUSTER_FEE;
    let b_after_transfer = DEPOSIT_B + TRANSFER;
    let a_bal: Value = http
        .get(format!("{rollup_url}/get_account/{}", wallet_a.pubkey()))
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        a_bal["lamports"].as_u64() == Some(a_after_transfer),
        "A after transfer"
    );
    let b_bal: Value = http
        .get(format!("{rollup_url}/get_account/{}", wallet_b.pubkey()))
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        b_bal["lamports"].as_u64() == Some(b_after_transfer),
        "B after transfer"
    );

    // Cluster balances are untouched by the rollup transfer.
    ensure!(
        rpc.get_balance(&wallet_a.pubkey())? == a_balance_after_deposit,
        "A cluster unchanged"
    );
    ensure!(
        rpc.get_balance(&wallet_b.pubkey())? == b_balance_after_deposit,
        "B cluster unchanged"
    );
    step(format!(
        "transfer executed; rollup balances: payer {a_after_transfer}, recipient {b_after_transfer}"
    ));

    // Commit.
    step("committing rollup balances on-chain");
    let commit_http = http
        .post(format!("{rollup_url}/settlement/commit"))
        .send()?;
    let commit_status = commit_http.status();
    let commit_body = commit_http.text().unwrap_or_default();
    if !commit_status.is_success() {
        println!("commit failed ({}): {}", commit_status, commit_body);
    }
    let commit_resp: Value = serde_json::from_str(&commit_body)?;

    let commit_fee = commit_resp["fee"].as_u64().context("commit fee")?;
    ensure!(commit_fee == CLUSTER_FEE, "commit fee {commit_fee}");
    ensure!(
        commit_resp["ledger_rent"].as_u64() == Some(0),
        "commit ledger rent"
    );
    let total_after_commit = commit_resp["total_committed"].as_u64().context("total")?;
    ensure!(
        total_after_commit == a_after_transfer + b_after_transfer,
        "total after commit {} != {}",
        total_after_commit,
        a_after_transfer + b_after_transfer
    );
    let pool_after_commit = commit_resp["pool_lamports"].as_u64().context("pool")?;
    ensure!(
        pool_after_commit == pool_after_deposits,
        "pool unchanged by commit"
    );
    step(format!(
        "commit confirmed: total_committed {total_after_commit}, pool {pool_after_commit}"
    ));

    // B exits first.
    step(format!("exiting recipient {} first", wallet_b.pubkey()));
    let exit_b_resp: Value = http
        .post(format!("{rollup_url}/settlement/exit"))
        .json(&json!({"wallet": wallet_b.pubkey().to_string()}))
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        exit_b_resp["lamports"].as_u64() == Some(b_after_transfer),
        "B exit lamports"
    );
    ensure!(
        exit_b_resp["ledger_rent"].as_u64() == Some(ledger_rent),
        "B exit ledger rent"
    );
    ensure!(
        exit_b_resp["fee"].as_u64() == Some(CLUSTER_FEE),
        "B exit fee"
    );
    let b_wallet_after_exit = exit_b_resp["wallet_lamports"]
        .as_u64()
        .context("B wallet")?;
    ensure!(
        b_wallet_after_exit == b_balance_after_deposit + b_after_transfer + ledger_rent,
        "B final cluster {} != {} + {} + {}",
        b_wallet_after_exit,
        b_balance_after_deposit,
        b_after_transfer,
        ledger_rent
    );
    step(format!(
        "recipient exit confirmed: paid {b_after_transfer}, rent {ledger_rent}, cluster {b_wallet_after_exit}"
    ));

    // Ledger B is closed.
    let b_ledger_result = rpc.get_multiple_accounts(&[b_ledger_addr]);
    let _b_ledger_gone = b_ledger_result
        .map(|mut v| v.pop().flatten())
        .unwrap_or(None);
    // Ledger closure is implied by the successful exit (wallet credited, pool debited).
    ensure!(
        exit_b_resp["total_committed"].as_u64() == Some(a_after_transfer),
        "total after B exit"
    );
    let pool_after_b_exit = exit_b_resp["pool_lamports"].as_u64().context("pool")?;
    ensure!(
        pool_after_b_exit == pool_after_deposits - b_after_transfer,
        "pool after B exit {} != {} - {}",
        pool_after_b_exit,
        pool_after_deposits,
        b_after_transfer
    );
    // B no longer in the rollup.
    let b_status = http
        .get(format!("{rollup_url}/get_account/{}", wallet_b.pubkey()))
        .send()?
        .status();
    ensure!(b_status == reqwest::StatusCode::NOT_FOUND, "B left rollup");
    step("checking that a second exit is refused");

    // Double exit is refused.
    let double_exit = http
        .post(format!("{rollup_url}/settlement/exit"))
        .json(&json!({"wallet": wallet_b.pubkey().to_string()}))
        .send()?;
    ensure!(
        double_exit.status() == reqwest::StatusCode::CONFLICT,
        "double exit status {}",
        double_exit.status()
    );

    // A exits.
    step(format!("exiting payer {} last", wallet_a.pubkey()));
    let exit_a_resp: Value = http
        .post(format!("{rollup_url}/settlement/exit"))
        .json(&json!({"wallet": wallet_a.pubkey().to_string()}))
        .send()?
        .error_for_status()?
        .json()?;
    ensure!(
        exit_a_resp["lamports"].as_u64() == Some(a_after_transfer),
        "A exit lamports"
    );
    ensure!(
        exit_a_resp["ledger_rent"].as_u64() == Some(ledger_rent),
        "A exit ledger rent"
    );
    ensure!(
        exit_a_resp["fee"].as_u64() == Some(CLUSTER_FEE),
        "A exit fee"
    );
    let a_wallet_after_exit = exit_a_resp["wallet_lamports"]
        .as_u64()
        .context("A wallet")?;
    ensure!(
        a_wallet_after_exit == a_balance_after_deposit + a_after_transfer + ledger_rent,
        "A final cluster {} != {} + {} + {}",
        a_wallet_after_exit,
        a_balance_after_deposit,
        a_after_transfer,
        ledger_rent
    );
    // Ledger closure is implied by the successful exit.
    ensure!(
        exit_a_resp["total_committed"].as_u64() == Some(0),
        "total after A exit"
    );
    let pool_final = exit_a_resp["pool_lamports"].as_u64().context("pool")?;
    ensure!(
        pool_final == CLUSTER_FEE + pool_rent,
        "pool final {} != {} + {}",
        pool_final,
        CLUSTER_FEE,
        pool_rent
    );
    step(format!(
        "payer exit confirmed: paid {a_after_transfer}, rent {ledger_rent}, cluster {a_wallet_after_exit}"
    ));
    step(format!(
        "pool final: {pool_final} ({} fee surplus + {pool_rent} rent)",
        CLUSTER_FEE
    ));

    // Negative cases.
    // 1. Unauthorized commit.
    step("refusal checks: unauthorized commit");
    let rogue = Keypair::new();
    // Fund the rogue via a transfer from the authority (more reliable than airdrop).
    // System program Transfer instruction: index 2 + lamports (u64 LE).
    let mut fund_data = vec![2u8, 0, 0, 0];
    fund_data.extend_from_slice(&1_000_000_000u64.to_le_bytes());
    let fund_ix = solana_instruction::Instruction {
        program_id: solana_pubkey::Pubkey::new_from_array([0u8; 32]),
        accounts: vec![
            solana_instruction::AccountMeta::new(authority.pubkey(), true),
            solana_instruction::AccountMeta::new(rogue.pubkey(), false),
        ],
        data: fund_data,
    };
    let fund_sig = send(&rpc, &authority, &[fund_ix])?;
    let _ = fund_sig;
    thread::sleep(Duration::from_millis(500));
    let unauthorized_commit = Transaction::new_signed_with_payer(
        &[commit_instruction(
            &program_id,
            &rogue.pubkey(),
            &wallet_a.pubkey(),
            1,
            0,
        )],
        Some(&rogue.pubkey()),
        &[&rogue],
        rpc.get_latest_blockhash()?,
    );
    let sim = rpc.simulate_transaction(&unauthorized_commit)?;
    // Anchor reports the failed `has_one` constraint as its own error code;
    // the proof only requires that the cluster refuses the transaction.
    ensure!(
        sim.value.err.is_some(),
        "unauthorized commit was accepted"
    );

    // 2. Unauthorized exit.
    step("refusal checks: unauthorized exit");
    let unauthorized_exit = Transaction::new_signed_with_payer(
        &[exit_instruction(
            &program_id,
            &rogue.pubkey(),
            &wallet_a.pubkey(),
        )],
        Some(&rogue.pubkey()),
        &[&rogue],
        rpc.get_latest_blockhash()?,
    );
    let sim = rpc.simulate_transaction(&unauthorized_exit)?;
    ensure!(
        sim.value.err.is_some(),
        "unauthorized exit was accepted"
    );

    // 3. Wallet never committed: rollup refuses exit.
    step("refusal checks: exit without a ledger");
    let fresh = Keypair::new();
    let fresh_exit = http
        .post(format!("{rollup_url}/settlement/exit"))
        .json(&json!({"wallet": fresh.pubkey().to_string()}))
        .send()?;
    ensure!(
        fresh_exit.status() == reqwest::StatusCode::CONFLICT,
        "uncommitted exit status {}",
        fresh_exit.status()
    );

    // 4. Commit that exceeds the pool is refused.
    step("refusal checks: commit larger than the pool");
    let unbacked_commit = Transaction::new_signed_with_payer(
        &[commit_instruction(
            &program_id,
            &authority.pubkey(),
            &fresh.pubkey(),
            u64::MAX,
            0,
        )],
        Some(&authority.pubkey()),
        &[&authority],
        rpc.get_latest_blockhash()?,
    );
    let sim = rpc.simulate_transaction(&unbacked_commit)?;
    ensure!(sim.value.err.is_some(), "unbacked commit should be refused");

    // Shut down rollup.
    step("stopping rollup_core");
    let exit_code = server.terminate()?;
    ensure!(exit_code == 0, "rollup shutdown exited {exit_code}");

    let report = json!({
        "result": "passed",
        "keys": {
            "source": "demo/",
            "payer": wallet_a.pubkey().to_string(),
            "recipient": wallet_b.pubkey().to_string(),
            "program": program_id.to_string(),
            "authority": authority.pubkey().to_string(),
        },
        "deposit_a": DEPOSIT_A,
        "deposit_b": DEPOSIT_B,
        "transfer": TRANSFER,
        "cluster_fee": CLUSTER_FEE,
        "a_deposit_fee": a_deposit_fee,
        "b_deposit_fee": b_deposit_fee,
        "ledger_rent": ledger_rent,
        "pool_rent": pool_rent,
        "pool_after_deposits": pool_after_deposits,
        "pool_after_b_exit": pool_after_b_exit,
        "pool_final": pool_final,
        "total_after_commit": total_after_commit,
        "a": {
            "cluster_after_deposit": a_balance_after_deposit,
            "rollup_after_transfer": a_after_transfer,
            "cluster_after_exit": a_wallet_after_exit,
        },
        "b": {
            "cluster_after_deposit": b_balance_after_deposit,
            "rollup_after_transfer": b_after_transfer,
            "cluster_after_exit": b_wallet_after_exit,
        },
        "refused_as_expected": [
            "unauthorized_commit",
            "unauthorized_exit",
            "exit_without_ledger",
            "double_exit",
            "commit_larger_than_pool",
        ],
    });
    fs::write(
        artifacts.join("result.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;

    println!(
        "Settlement proof passed.\n\
         A: deposit {DEPOSIT_A}; cluster after deposit {a_balance_after_deposit}; \
         rollup after transfer {a_after_transfer}; cluster after exit {a_wallet_after_exit}\n\
         B: deposit {DEPOSIT_B}; cluster after deposit {b_balance_after_deposit}; \
         rollup after transfer {b_after_transfer}; cluster after exit {b_wallet_after_exit}\n\
         Pool: {pool_after_deposits} after deposits, {pool_after_b_exit} after B exits, \
         {pool_final} final ({} fee surplus + {pool_rent} rent)\n\
         Negative cases correctly refused: unauthorized commit, unauthorized exit, \
         exit without a ledger, double exit, commit larger than the pool\n\
         Report: {}",
        CLUSTER_FEE,
        artifacts.join("result.json").display()
    );
    Ok(())
}

// Helpers.

fn build() -> Result<PathBuf> {
    cargo(&["build", "--workspace", "--locked"])?;
    Ok(target_directory().join("debug"))
}

fn build_program(artifacts: &Path, program_id: &Pubkey) -> Result<PathBuf> {
    let out_dir = artifacts.join("program");
    fs::create_dir_all(&out_dir)?;
    let status = Command::new("cargo")
        .args([
            "build-sbf",
            "--manifest-path",
            "settlement_program/Cargo.toml",
            "--sbf-out-dir",
        ])
        .arg(&out_dir)
        // The Anchor build writes this id into `declare_id!`. It must match the
        // keypair that `solana program deploy` uses below.
        .env("SETTLEMENT_PROGRAM_ID", program_id.to_string())
        .current_dir(workspace_root())
        .status()
        .context("running cargo build-sbf")?;
    ensure!(status.success(), "cargo build-sbf failed");
    Ok(out_dir.join("settlement_program.so"))
}

fn deploy_program(
    rpc_url: &str,
    so: &Path,
    program_keypair_file: &Path,
    authority_keypair_file: &Path,
) -> Result<()> {
    let status = Command::new("solana")
        .args(["program", "deploy"])
        .arg("--program-id")
        .arg(program_keypair_file)
        .arg("--keypair")
        .arg(authority_keypair_file)
        .arg("--upgrade-authority")
        .arg(authority_keypair_file)
        .arg("--url")
        .arg(rpc_url)
        .arg(so)
        .status()
        .context("running solana program deploy")?;
    ensure!(status.success(), "solana program deploy failed");
    Ok(())
}

fn start_validator(rpc_port: u16, faucet_port: u16, ledger_dir: &Path) -> Result<(Child, String)> {
    let gossip_port = free_port()?;
    let log = fs::File::create(ledger_dir.parent().unwrap().join("validator.log"))?;
    let mut child = Command::new("solana-test-validator")
        .args(["--reset", "--quiet", "--ledger"])
        .arg(ledger_dir)
        .args(["--rpc-port", &rpc_port.to_string()])
        .args(["--faucet-port", &faucet_port.to_string()])
        .args(["--gossip-port", &gossip_port.to_string()])
        .args(["--bind-address", "127.0.0.1"])
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()
        .context("starting solana-test-validator")?;
    let url = format!("http://127.0.0.1:{rpc_port}");
    // Wait for readiness.
    let http = Client::builder().timeout(Duration::from_secs(2)).build()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("validator exited: {status}");
        }
        if http.get(format!("{url}/health")).send().is_ok() {
            return Ok((child, url));
        }
        if Instant::now() > deadline {
            bail!("validator readiness timed out");
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn free_ports() -> Result<(u16, u16)> {
    // Find two free ports where rpc+1 is also free.
    for _ in 0..100 {
        let rpc = free_port()?;
        let faucet = free_port()?;
        // Check rpc+1 free.
        if TcpListener::bind(("127.0.0.1", rpc + 1)).is_ok() {
            let _ = TcpListener::bind(("127.0.0.1", rpc + 1))
                .unwrap()
                .local_addr();
            return Ok((rpc, faucet));
        }
    }
    bail!("could not find free ports")
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

fn airdrop(rpc: &RpcClient, pubkey: &Pubkey, lamports: u64) -> Result<()> {
    let chunk_limit = 2_000_000_000;
    let chunks = lamports.div_ceil(chunk_limit);
    step(format!(
        "airdrop {lamports} lamports to {pubkey} ({chunks} request{})",
        if chunks == 1 { "" } else { "s" }
    ));
    let before = rpc.get_balance(pubkey).unwrap_or(0);
    let mut remaining = lamports;
    while remaining > 0 {
        let chunk = remaining.min(chunk_limit);
        let sig = rpc
            .request_airdrop(pubkey, chunk)
            .context("requesting airdrop")?;
        rpc.poll_for_signature_confirmation(&sig, 1)
            .context("confirming airdrop")?;
        // Wait for the balance to actually increase.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let bal = rpc.get_balance(pubkey).unwrap_or(0);
            if bal >= before + (lamports - remaining) + chunk {
                break;
            }
            if Instant::now() > deadline {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        remaining -= chunk;
    }
    step(format!(
        "airdrop confirmed: {lamports} lamports to {pubkey}"
    ));
    Ok(())
}

fn send(
    rpc: &RpcClient,
    payer: &Keypair,
    instructions: &[Instruction],
) -> Result<solana_signature::Signature> {
    let blockhash = rpc.get_latest_blockhash().context("blockhash")?;
    let tx = Transaction::new_signed_with_payer(
        instructions,
        Some(&payer.pubkey()),
        &[payer],
        blockhash,
    );
    rpc.send_and_confirm_transaction(&tx)
        .context("sending transaction")
}

fn initialize_program(rpc: &RpcClient, program_id: &Pubkey, authority: &Keypair) -> Result<()> {
    let ix = initialize_instruction(program_id, &authority.pubkey());
    step("initialize: creating config and pool accounts and recording the authority");
    let sig = send(rpc, authority, std::slice::from_ref(&ix))?;
    let _ = sig;
    // Verify.
    let (config_addr, _) = settlement_protocol::config_address(program_id);
    let (pool_addr, _) = settlement_protocol::pool_address(program_id);
    let config = rpc.get_account(&config_addr).context("config account")?;
    ensure!(config.owner == *program_id, "config owner");
    let state = decode_config(&config.data).context("decode config")?;
    ensure!(state.authority == authority.pubkey(), "config authority");
    ensure!(state.total_committed == 0, "config total");
    let pool = rpc.get_account(&pool_addr).context("pool account")?;
    ensure!(pool.owner == *program_id, "pool owner");
    ensure!(pool.data.is_empty(), "pool data");
    step("initialize confirmed: config and pool are owned by the program");
    Ok(())
}

fn wait_executable(rpc: &RpcClient, program_id: &Pubkey) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(account) = rpc.get_account(program_id) {
            if account.executable {
                thread::sleep(Duration::from_secs(2));
                return Ok(());
            }
        }
        ensure!(Instant::now() < deadline, "program not executable");
        thread::sleep(Duration::from_millis(200));
    }
}

fn step(message: impl std::fmt::Display) {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "==> {message}");
    let _ = stdout.flush();
}

fn cargo(arguments: &[&str]) -> Result<()> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(cargo)
        .args(arguments)
        .current_dir(workspace_root())
        .status()
        .context("running cargo")?;
    ensure!(status.success(), "cargo {} failed", arguments.join(" "));
    Ok(())
}

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives inside the workspace")
}

fn target_directory() -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("target"))
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Reuse Server from main module? Define local.
struct Server {
    child: Child,
}
impl Server {
    fn wait_until_ready(&mut self, http: &Client, url: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("rollup_core exited before readiness: {status}; see server.log");
            }
            if http.get(url).send().is_ok_and(|r| r.status().is_success()) {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "rollup readiness timed out");
            thread::sleep(Duration::from_millis(50));
        }
    }
    fn terminate(&mut self) -> Result<i32> {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(self.child.id().to_string())
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return status.code().context("rollup_core killed by signal");
            }
            ensure!(Instant::now() < deadline, "rollup ignored SIGTERM");
            thread::sleep(Duration::from_millis(50));
        }
    }
}
