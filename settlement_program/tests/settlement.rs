//! Instruction tests for the Anchor settlement program on LiteSVM.
//!
//! The tests use the same instruction encoding as the rollup client: Anchor's
//! 8-byte discriminators and Borsh arguments. The program is compiled with
//! `cargo build-sbf` once and loaded at `settlement_program::ID`.

use std::{path::PathBuf, process::Command, sync::OnceLock};

use anchor_lang::prelude::{AccountDeserialize, Pubkey};
use litesvm::{types::FailedTransactionMetadata, LiteSVM};
use settlement_program::{Config, Ledger, CONFIG_SPACE, ID, LEDGER_SPACE};
use sha2::{Digest, Sha256};
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_message::Message;
use solana_signer::Signer;
use solana_system_interface::program as system_program;
use solana_transaction::Transaction;

const DEPOSIT_A: u64 = 2_000_000_000;
const DEPOSIT_B: u64 = 1_000_000_000;
const TRANSFER: u64 = 500_000_000;

fn program_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();

    BYTES.get_or_init(|| {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let out_dir = manifest_dir.join("target").join("litesvm");
        std::fs::create_dir_all(&out_dir).expect("creating the LiteSVM artifact directory");

        let status = Command::new("cargo")
            .args(["build-sbf", "--manifest-path"])
            .arg(manifest_dir.join("Cargo.toml"))
            .arg("--sbf-out-dir")
            .arg(&out_dir)
            // Build the same id that this test binary was compiled with.
            .env("SETTLEMENT_PROGRAM_ID", ID.to_string())
            .current_dir(&manifest_dir)
            .status()
            .expect("running cargo build-sbf");
        assert!(status.success(), "cargo build-sbf failed");

        std::fs::read(out_dir.join("settlement_program.so")).expect("reading the program binary")
    })
}

fn setup() -> (LiteSVM, Keypair) {
    let mut svm = LiteSVM::new();
    svm.add_program(ID, program_bytes())
        .expect("loading the program");

    let authority = Keypair::new();
    svm.airdrop(&authority.pubkey(), 100_000_000_000)
        .expect("funding the authority");
    set_upgrade_authority(&mut svm, &authority.pubkey());

    (svm, authority)
}

/// LiteSVM deploys with no upgrade authority. The Anchor program checks that
/// `Initialize` is signed by the program's upgrade authority, so give the
/// loaded program the test authority before initializing it.
fn set_upgrade_authority(svm: &mut LiteSVM, authority: &Pubkey) {
    let mut account = svm
        .get_account(&program_data_address())
        .expect("programdata account");

    // UpgradeableLoaderState::ProgramData is variant 3: u32 tag, u64 slot,
    // Option<Pubkey> authority.
    account.data[..4].copy_from_slice(&3u32.to_le_bytes());
    account.data[4..12].copy_from_slice(&0u64.to_le_bytes());
    account.data[12] = 1;
    account.data[13..45].copy_from_slice(authority.as_ref());

    svm.set_account(program_data_address(), account)
        .expect("writing the upgrade authority");
}

fn config_address() -> Pubkey {
    Pubkey::find_program_address(&[b"config"], &ID).0
}

fn pool_address() -> Pubkey {
    Pubkey::find_program_address(&[b"pool"], &ID).0
}

fn ledger_address(wallet: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"ledger", wallet.as_ref()], &ID).0
}

fn program_data_address() -> Pubkey {
    Pubkey::find_program_address(
        &[ID.as_ref()],
        &anchor_lang::solana_program::bpf_loader_upgradeable::id(),
    )
    .0
}

fn instruction_data(name: &str, arguments: &[u8]) -> Vec<u8> {
    let hash = Sha256::digest(format!("global:{name}").as_bytes());
    let mut data = hash[..8].to_vec();
    data.extend_from_slice(arguments);
    data
}

fn initialize_instruction(authority: &Pubkey) -> Instruction {
    Instruction {
        program_id: ID,
        accounts: vec![
            AccountMeta::new(*authority, true),
            AccountMeta::new(config_address(), false),
            AccountMeta::new(pool_address(), false),
            AccountMeta::new_readonly(ID, false),
            AccountMeta::new_readonly(program_data_address(), false),
            AccountMeta::new_readonly(system_program::id(), false),
        ],
        data: instruction_data("initialize", &[]),
    }
}

fn deposit_instruction(wallet: &Pubkey, amount: u64) -> Instruction {
    Instruction {
        program_id: ID,
        accounts: vec![
            AccountMeta::new(*wallet, true),
            AccountMeta::new(ledger_address(wallet), false),
            AccountMeta::new(pool_address(), false),
            AccountMeta::new(config_address(), false),
            AccountMeta::new_readonly(system_program::id(), false),
        ],
        data: instruction_data("deposit", &amount.to_le_bytes()),
    }
}

fn commit_instruction(
    authority: &Pubkey,
    wallet: &Pubkey,
    balance: u64,
    paid_deposits: u64,
) -> Instruction {
    let mut arguments = balance.to_le_bytes().to_vec();
    arguments.extend_from_slice(&paid_deposits.to_le_bytes());

    Instruction {
        program_id: ID,
        accounts: vec![
            AccountMeta::new(*authority, true),
            AccountMeta::new(config_address(), false),
            AccountMeta::new_readonly(pool_address(), false),
            AccountMeta::new_readonly(*wallet, false),
            AccountMeta::new(ledger_address(wallet), false),
            AccountMeta::new_readonly(system_program::id(), false),
        ],
        data: instruction_data("commit", &arguments),
    }
}

fn exit_instruction(authority: &Pubkey, wallet: &Pubkey) -> Instruction {
    Instruction {
        program_id: ID,
        accounts: vec![
            AccountMeta::new(*authority, true),
            AccountMeta::new(config_address(), false),
            AccountMeta::new(pool_address(), false),
            AccountMeta::new(*wallet, false),
            AccountMeta::new(ledger_address(wallet), false),
        ],
        data: instruction_data("exit", &[]),
    }
}

fn send(
    svm: &mut LiteSVM,
    payer: &Keypair,
    signers: &[&Keypair],
    instruction: Instruction,
) -> Result<litesvm::types::TransactionMetadata, FailedTransactionMetadata> {
    // A fresh blockhash also keeps two identical instructions from being
    // rejected as the same transaction.
    svm.expire_blockhash();
    let blockhash = svm.latest_blockhash();
    let message = Message::new_with_blockhash(&[instruction], Some(&payer.pubkey()), &blockhash);
    let transaction = Transaction::new(signers, message, blockhash);
    svm.send_transaction(transaction)
}

fn initialize(svm: &mut LiteSVM, authority: &Keypair) {
    send(
        svm,
        authority,
        &[authority],
        initialize_instruction(&authority.pubkey()),
    )
    .expect("initializing the program");
}

fn read_config(svm: &LiteSVM) -> Config {
    let account = svm.get_account(&config_address()).expect("config account");
    assert_eq!(account.owner, ID);
    let mut data = account.data.as_slice();
    Config::try_deserialize(&mut data).expect("decoding the config")
}

fn read_ledger(svm: &LiteSVM, wallet: &Pubkey) -> Ledger {
    let account = svm
        .get_account(&ledger_address(wallet))
        .expect("ledger account");
    assert_eq!(account.owner, ID);
    let mut data = account.data.as_slice();
    Ledger::try_deserialize(&mut data).expect("decoding the ledger")
}

fn assert_failed_with(error: &FailedTransactionMetadata, needle: &str) {
    let logs = error.meta.logs.join("\n");
    assert!(
        logs.contains(needle) || format!("{error:?}").contains(needle),
        "expected {needle}, got err={:?}\nlogs:\n{logs}",
        error.err
    );
}

#[test]
fn initialize_creates_config_and_pool() {
    let (mut svm, authority) = setup();
    initialize(&mut svm, &authority);

    let config = read_config(&svm);
    assert_eq!(config.authority, authority.pubkey());
    assert_eq!(config.total_committed, 0);
    assert_eq!(
        svm.get_account(&config_address()).unwrap().data.len(),
        CONFIG_SPACE
    );

    let pool = svm.get_account(&pool_address()).expect("pool account");
    assert_eq!(pool.owner, ID);
    assert!(pool.data.is_empty());
    assert_eq!(pool.lamports, svm.minimum_balance_for_rent_exemption(0));

    let error = send(
        &mut svm,
        &authority,
        &[&authority],
        initialize_instruction(&authority.pubkey()),
    )
    .unwrap_err();
    assert_failed_with(&error, "already in use");
}

#[test]
fn initialize_requires_the_upgrade_authority() {
    let (mut svm, _upgrade_authority) = setup();
    let stranger = Keypair::new();
    svm.airdrop(&stranger.pubkey(), 10_000_000_000).unwrap();

    let error = send(
        &mut svm,
        &stranger,
        &[&stranger],
        initialize_instruction(&stranger.pubkey()),
    )
    .unwrap_err();
    assert_failed_with(&error, "ConstraintRaw");
}

#[test]
fn deposit_credits_the_ledger_and_the_pool() {
    let (mut svm, authority) = setup();
    initialize(&mut svm, &authority);

    let wallet = Keypair::new();
    svm.airdrop(&wallet.pubkey(), 10_000_000_000).unwrap();
    let wallet_before = svm.get_account(&wallet.pubkey()).unwrap().lamports;
    let ledger_rent = svm.minimum_balance_for_rent_exemption(LEDGER_SPACE);

    let metadata = send(
        &mut svm,
        &wallet,
        &[&wallet],
        deposit_instruction(&wallet.pubkey(), DEPOSIT_A),
    )
    .expect("depositing");

    let ledger = read_ledger(&svm, &wallet.pubkey());
    assert_eq!(ledger.wallet, wallet.pubkey());
    assert_eq!(ledger.committed, DEPOSIT_A);
    assert_eq!(ledger.deposited, DEPOSIT_A);
    assert_eq!(ledger.paid_deposits, 0);

    let wallet_after = svm.get_account(&wallet.pubkey()).unwrap().lamports;
    assert_eq!(
        wallet_before - wallet_after,
        DEPOSIT_A + ledger_rent + metadata.fee
    );

    let config = read_config(&svm);
    assert_eq!(config.total_committed, DEPOSIT_A);
    assert_eq!(
        svm.get_account(&pool_address()).unwrap().lamports,
        DEPOSIT_A + svm.minimum_balance_for_rent_exemption(0)
    );

    let error = send(
        &mut svm,
        &wallet,
        &[&wallet],
        deposit_instruction(&wallet.pubkey(), 0),
    )
    .unwrap_err();
    assert_failed_with(&error, "InvalidAmount");
}

#[test]
fn commit_sets_absolute_balances_and_keeps_late_deposits() {
    let (mut svm, authority) = setup();
    initialize(&mut svm, &authority);

    let a = Keypair::new();
    let b = Keypair::new();
    svm.airdrop(&a.pubkey(), 10_000_000_000).unwrap();
    svm.airdrop(&b.pubkey(), 10_000_000_000).unwrap();

    send(
        &mut svm,
        &a,
        &[&a],
        deposit_instruction(&a.pubkey(), DEPOSIT_A),
    )
    .unwrap();
    send(
        &mut svm,
        &b,
        &[&b],
        deposit_instruction(&b.pubkey(), DEPOSIT_B),
    )
    .unwrap();

    // A pays B 0.5 SOL in the rollup; the pool does not move.
    let pool_before = svm.get_account(&pool_address()).unwrap().lamports;
    send(
        &mut svm,
        &authority,
        &[&authority],
        commit_instruction(
            &authority.pubkey(),
            &a.pubkey(),
            DEPOSIT_A - TRANSFER,
            DEPOSIT_A,
        ),
    )
    .unwrap();
    send(
        &mut svm,
        &authority,
        &[&authority],
        commit_instruction(
            &authority.pubkey(),
            &b.pubkey(),
            DEPOSIT_B + TRANSFER,
            DEPOSIT_B,
        ),
    )
    .unwrap();

    assert_eq!(
        read_ledger(&svm, &a.pubkey()).committed,
        DEPOSIT_A - TRANSFER
    );
    assert_eq!(
        read_ledger(&svm, &b.pubkey()).committed,
        DEPOSIT_B + TRANSFER
    );
    assert_eq!(read_config(&svm).total_committed, DEPOSIT_A + DEPOSIT_B);
    assert_eq!(read_ledger(&svm, &a.pubkey()).paid_deposits, DEPOSIT_A);
    assert_eq!(read_ledger(&svm, &b.pubkey()).paid_deposits, DEPOSIT_B);
    assert_eq!(
        svm.get_account(&pool_address()).unwrap().lamports,
        pool_before
    );

    // A late deposit above `paid_deposits` is added to the next commit.
    send(&mut svm, &a, &[&a], deposit_instruction(&a.pubkey(), 100)).unwrap();
    send(
        &mut svm,
        &authority,
        &[&authority],
        commit_instruction(
            &authority.pubkey(),
            &a.pubkey(),
            DEPOSIT_A - TRANSFER,
            DEPOSIT_A,
        ),
    )
    .unwrap();
    let ledger = read_ledger(&svm, &a.pubkey());
    assert_eq!(ledger.committed, DEPOSIT_A - TRANSFER + 100);
    assert_eq!(ledger.paid_deposits, DEPOSIT_A);
}

#[test]
fn exit_pays_committed_and_returns_ledger_rent() {
    let (mut svm, authority) = setup();
    initialize(&mut svm, &authority);

    let wallet = Keypair::new();
    svm.airdrop(&wallet.pubkey(), 10_000_000_000).unwrap();
    send(
        &mut svm,
        &wallet,
        &[&wallet],
        deposit_instruction(&wallet.pubkey(), DEPOSIT_A),
    )
    .unwrap();
    send(
        &mut svm,
        &authority,
        &[&authority],
        commit_instruction(
            &authority.pubkey(),
            &wallet.pubkey(),
            DEPOSIT_A - TRANSFER,
            DEPOSIT_A,
        ),
    )
    .unwrap();

    let wallet_before = svm.get_account(&wallet.pubkey()).unwrap().lamports;
    let ledger_rent = svm.minimum_balance_for_rent_exemption(LEDGER_SPACE);
    let pool_rent = svm.minimum_balance_for_rent_exemption(0);

    send(
        &mut svm,
        &authority,
        &[&authority],
        exit_instruction(&authority.pubkey(), &wallet.pubkey()),
    )
    .expect("exiting");

    assert_eq!(
        svm.get_account(&wallet.pubkey()).unwrap().lamports,
        wallet_before + DEPOSIT_A - TRANSFER + ledger_rent
    );
    assert!(svm.get_account(&ledger_address(&wallet.pubkey())).is_none());
    assert_eq!(read_config(&svm).total_committed, 0);
    assert_eq!(
        svm.get_account(&pool_address()).unwrap().lamports,
        TRANSFER + pool_rent
    );

    let error = send(
        &mut svm,
        &authority,
        &[&authority],
        exit_instruction(&authority.pubkey(), &wallet.pubkey()),
    )
    .unwrap_err();
    assert_failed_with(&error, "AccountNotInitialized");
}

#[test]
fn unauthorized_commit_and_exit_are_refused() {
    let (mut svm, authority) = setup();
    initialize(&mut svm, &authority);

    let wallet = Keypair::new();
    svm.airdrop(&wallet.pubkey(), 10_000_000_000).unwrap();
    send(
        &mut svm,
        &wallet,
        &[&wallet],
        deposit_instruction(&wallet.pubkey(), DEPOSIT_A),
    )
    .unwrap();

    let rogue = Keypair::new();
    svm.airdrop(&rogue.pubkey(), 10_000_000_000).unwrap();

    let error = send(
        &mut svm,
        &rogue,
        &[&rogue],
        commit_instruction(&rogue.pubkey(), &wallet.pubkey(), 1, 0),
    )
    .unwrap_err();
    assert_failed_with(&error, "ConstraintHasOne");

    let error = send(
        &mut svm,
        &rogue,
        &[&rogue],
        exit_instruction(&rogue.pubkey(), &wallet.pubkey()),
    )
    .unwrap_err();
    assert_failed_with(&error, "ConstraintHasOne");
}

#[test]
fn exit_without_a_ledger_and_unbacked_commit_are_refused() {
    let (mut svm, authority) = setup();
    initialize(&mut svm, &authority);

    let wallet = Keypair::new();
    svm.airdrop(&wallet.pubkey(), 10_000_000_000).unwrap();

    let error = send(
        &mut svm,
        &authority,
        &[&authority],
        exit_instruction(&authority.pubkey(), &wallet.pubkey()),
    )
    .unwrap_err();
    assert_failed_with(&error, "AccountNotInitialized");

    let pool = svm.get_account(&pool_address()).unwrap().lamports;
    let error = send(
        &mut svm,
        &authority,
        &[&authority],
        commit_instruction(&authority.pubkey(), &wallet.pubkey(), pool + 1, 0),
    )
    .unwrap_err();
    assert_failed_with(&error, "InsufficientPool");
}
