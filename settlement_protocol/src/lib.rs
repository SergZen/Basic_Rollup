//! Wire format shared by the Anchor settlement program and its clients.
//!
//! Anchor uses an 8-byte instruction discriminator (`sha256("global:<name>")`)
//! and Borsh-encodes the arguments. Program accounts use an 8-byte account
//! discriminator (`sha256("account:<Name>")`) followed by the Borsh fields.
//! The constants below are the hashes for the instructions and accounts in
//! `settlement_program/`; the unit tests recompute them.
//!
//! Accounts:
//!
//! - `config` (PDA `["config"]`): `authority` and `total_committed`. It names
//!   the only key allowed to commit and exit.
//! - `pool` (PDA `["pool"]`, no data): holds every deposited lamport.
//! - `ledger` (PDA `["ledger", wallet]`): the wallet's committed balance, the
//!   total it has deposited, and the part of that total already included in the
//!   committed balance. The last field lets a commit include deposits that
//!   arrived after the sequencer read the ledger.

use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;
use solana_sdk_ids::bpf_loader_upgradeable;

/// `sha256("account:Config")[..8]`.
pub const CONFIG_DISCRIMINATOR: [u8; 8] = [0x9b, 0x0c, 0xaa, 0xe0, 0x1e, 0xfa, 0xcc, 0x82];
/// `sha256("account:Ledger")[..8]`.
pub const LEDGER_DISCRIMINATOR: [u8; 8] = [0x2b, 0x29, 0x15, 0xd5, 0xb4, 0xb0, 0x5f, 0x20];

/// `sha256("global:initialize")[..8]`.
pub const INITIALIZE_DISCRIMINATOR: [u8; 8] = [0xaf, 0xaf, 0x6d, 0x1f, 0x0d, 0x98, 0x9b, 0xed];
/// `sha256("global:deposit")[..8]`.
pub const DEPOSIT_DISCRIMINATOR: [u8; 8] = [0xf2, 0x23, 0xc6, 0x89, 0x52, 0xe1, 0xf2, 0xb6];
/// `sha256("global:commit")[..8]`.
pub const COMMIT_DISCRIMINATOR: [u8; 8] = [0xdf, 0x8c, 0x8e, 0xa5, 0xe5, 0xd0, 0x9c, 0x4a];
/// `sha256("global:exit")[..8]`.
pub const EXIT_DISCRIMINATOR: [u8; 8] = [0xea, 0x20, 0x0c, 0x47, 0x7e, 0x05, 0xdb, 0xa0];

/// Anchor discriminator + authority + total_committed.
pub const CONFIG_SIZE: usize = 8 + 32 + 8;
/// Anchor discriminator + wallet + committed + deposited + paid_deposits.
pub const LEDGER_SIZE: usize = 8 + 32 + 8 + 8 + 8;

pub const CONFIG_SEED: &[u8] = b"config";
pub const POOL_SEED: &[u8] = b"pool";
pub const LEDGER_SEED: &[u8] = b"ledger";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigState {
    pub authority: Pubkey,
    pub total_committed: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LedgerState {
    pub wallet: Pubkey,
    pub committed: u64,
    pub deposited: u64,
    pub paid_deposits: u64,
}

pub fn config_address(program_id: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[CONFIG_SEED], program_id)
}

pub fn pool_address(program_id: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[POOL_SEED], program_id)
}

pub fn ledger_address(program_id: &Pubkey, wallet: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[LEDGER_SEED, wallet.as_ref()], program_id)
}

pub fn programdata_address(program_id: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(&[program_id.as_ref()], &bpf_loader_upgradeable::id())
}

pub fn decode_config(data: &[u8]) -> Option<ConfigState> {
    if data.len() != CONFIG_SIZE || data[..8] != CONFIG_DISCRIMINATOR {
        return None;
    }
    Some(ConfigState {
        authority: Pubkey::new_from_array(data[8..40].try_into().ok()?),
        total_committed: u64::from_le_bytes(data[40..48].try_into().ok()?),
    })
}

pub fn decode_ledger(data: &[u8]) -> Option<LedgerState> {
    if data.len() != LEDGER_SIZE || data[..8] != LEDGER_DISCRIMINATOR {
        return None;
    }
    Some(LedgerState {
        wallet: Pubkey::new_from_array(data[8..40].try_into().ok()?),
        committed: u64::from_le_bytes(data[40..48].try_into().ok()?),
        deposited: u64::from_le_bytes(data[48..56].try_into().ok()?),
        paid_deposits: u64::from_le_bytes(data[56..64].try_into().ok()?),
    })
}

/// Creates `config` and `pool`. Anchor checks that the payer is the program's
/// upgrade authority, which the program reads from its programdata account.
pub fn initialize_instruction(program_id: &Pubkey, authority: &Pubkey) -> Instruction {
    let (config, _) = config_address(program_id);
    let (pool, _) = pool_address(program_id);
    let (programdata, _) = programdata_address(program_id);

    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new(*authority, true),
            AccountMeta::new(config, false),
            AccountMeta::new(pool, false),
            AccountMeta::new_readonly(*program_id, false),
            AccountMeta::new_readonly(programdata, false),
            AccountMeta::new_readonly(solana_system_interface::program::id(), false),
        ],
        data: INITIALIZE_DISCRIMINATOR.to_vec(),
    }
}

/// Moves `lamports` from the wallet into the pool and credits its ledger.
pub fn deposit_instruction(program_id: &Pubkey, wallet: &Pubkey, lamports: u64) -> Instruction {
    let (config, _) = config_address(program_id);
    let (pool, _) = pool_address(program_id);
    let (ledger, _) = ledger_address(program_id, wallet);

    let mut data = DEPOSIT_DISCRIMINATOR.to_vec();
    data.extend_from_slice(&lamports.to_le_bytes());

    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new(*wallet, true),
            AccountMeta::new(ledger, false),
            AccountMeta::new(pool, false),
            AccountMeta::new(config, false),
            AccountMeta::new_readonly(solana_system_interface::program::id(), false),
        ],
        data,
    }
}

/// Sets the wallet's committed balance. `paid_deposits` is the `deposited`
/// value already included in `balance`; any deposit above it is added by the
/// program, so a deposit racing the commit is not lost.
pub fn commit_instruction(
    program_id: &Pubkey,
    authority: &Pubkey,
    wallet: &Pubkey,
    balance: u64,
    paid_deposits: u64,
) -> Instruction {
    let (config, _) = config_address(program_id);
    let (pool, _) = pool_address(program_id);
    let (ledger, _) = ledger_address(program_id, wallet);

    let mut data = COMMIT_DISCRIMINATOR.to_vec();
    data.extend_from_slice(&balance.to_le_bytes());
    data.extend_from_slice(&paid_deposits.to_le_bytes());

    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new(*authority, true),
            AccountMeta::new(config, false),
            AccountMeta::new_readonly(pool, false),
            AccountMeta::new_readonly(*wallet, false),
            AccountMeta::new(ledger, false),
            AccountMeta::new(solana_system_interface::program::id(), false),
        ],
        data,
    }
}

/// Pays the wallet's committed balance from the pool and closes its ledger,
/// returning the ledger's rent to the wallet.
pub fn exit_instruction(program_id: &Pubkey, authority: &Pubkey, wallet: &Pubkey) -> Instruction {
    let (config, _) = config_address(program_id);
    let (pool, _) = pool_address(program_id);
    let (ledger, _) = ledger_address(program_id, wallet);

    Instruction {
        program_id: *program_id,
        accounts: vec![
            AccountMeta::new(*authority, true),
            AccountMeta::new(config, false),
            AccountMeta::new(pool, false),
            AccountMeta::new(*wallet, false),
            AccountMeta::new(ledger, false),
        ],
        data: EXIT_DISCRIMINATOR.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn discriminator(prefix: &str, name: &str) -> [u8; 8] {
        let hash = Sha256::digest(format!("{prefix}{name}").as_bytes());
        hash[..8].try_into().unwrap()
    }

    fn program_id() -> Pubkey {
        Pubkey::new_from_array([9; 32])
    }

    #[test]
    fn discriminators_match_anchor() {
        assert_eq!(
            INITIALIZE_DISCRIMINATOR,
            discriminator("global:", "initialize")
        );
        assert_eq!(DEPOSIT_DISCRIMINATOR, discriminator("global:", "deposit"));
        assert_eq!(COMMIT_DISCRIMINATOR, discriminator("global:", "commit"));
        assert_eq!(EXIT_DISCRIMINATOR, discriminator("global:", "exit"));
        assert_eq!(CONFIG_DISCRIMINATOR, discriminator("account:", "Config"));
        assert_eq!(LEDGER_DISCRIMINATOR, discriminator("account:", "Ledger"));
    }

    #[test]
    fn addresses_are_deterministic_and_wallet_specific() {
        let program = program_id();
        assert_eq!(config_address(&program), config_address(&program));
        assert_ne!(config_address(&program).0, pool_address(&program).0);

        let a = Pubkey::new_from_array([1; 32]);
        let b = Pubkey::new_from_array([2; 32]);
        assert_ne!(
            ledger_address(&program, &a).0,
            ledger_address(&program, &b).0
        );
        assert_eq!(ledger_address(&program, &a), ledger_address(&program, &a));
    }

    #[test]
    fn instructions_carry_their_discriminators_and_amounts() {
        let program = program_id();
        let wallet = Pubkey::new_from_array([1; 32]);
        let authority = Pubkey::new_from_array([3; 32]);

        let initialize = initialize_instruction(&program, &authority);
        assert_eq!(initialize.data, INITIALIZE_DISCRIMINATOR);
        assert_eq!(initialize.accounts.len(), 6);
        assert_eq!(initialize.accounts[0].pubkey, authority);
        assert!(initialize.accounts[0].is_signer);
        assert_eq!(initialize.accounts[3].pubkey, program);
        assert_eq!(
            initialize.accounts[4].pubkey,
            programdata_address(&program).0
        );

        let deposit = deposit_instruction(&program, &wallet, 7);
        assert_eq!(deposit.data[..8], DEPOSIT_DISCRIMINATOR);
        assert_eq!(&deposit.data[8..], &7u64.to_le_bytes());
        assert_eq!(deposit.accounts.len(), 5);

        let commit = commit_instruction(&program, &authority, &wallet, 11, 3);
        assert_eq!(commit.data[..8], COMMIT_DISCRIMINATOR);
        assert_eq!(&commit.data[8..16], &11u64.to_le_bytes());
        assert_eq!(&commit.data[16..], &3u64.to_le_bytes());
        assert_eq!(commit.accounts.len(), 6);

        let exit = exit_instruction(&program, &authority, &wallet);
        assert_eq!(exit.data, EXIT_DISCRIMINATOR);
        assert_eq!(exit.accounts.len(), 5);
    }

    #[test]
    fn account_layouts_decode() {
        let wallet = Pubkey::new_from_array([1; 32]);
        let authority = Pubkey::new_from_array([3; 32]);

        let mut config = vec![0; CONFIG_SIZE];
        config[..8].copy_from_slice(&CONFIG_DISCRIMINATOR);
        config[8..40].copy_from_slice(authority.as_ref());
        config[40..48].copy_from_slice(&42u64.to_le_bytes());
        assert_eq!(
            decode_config(&config),
            Some(ConfigState {
                authority,
                total_committed: 42
            })
        );

        let mut ledger = vec![0; LEDGER_SIZE];
        ledger[..8].copy_from_slice(&LEDGER_DISCRIMINATOR);
        ledger[8..40].copy_from_slice(wallet.as_ref());
        ledger[40..48].copy_from_slice(&7u64.to_le_bytes());
        ledger[48..56].copy_from_slice(&9u64.to_le_bytes());
        ledger[56..64].copy_from_slice(&8u64.to_le_bytes());
        assert_eq!(
            decode_ledger(&ledger),
            Some(LedgerState {
                wallet,
                committed: 7,
                deposited: 9,
                paid_deposits: 8
            })
        );

        assert_eq!(decode_config(&ledger), None);
        assert_eq!(decode_ledger(&config), None);
    }
}
