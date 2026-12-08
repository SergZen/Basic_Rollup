use std::{path::Path, time::Duration};

use anyhow::{ensure, Context, Result};
use serde::Serialize;
use settlement_protocol::{
    commit_instruction, decode_config, decode_ledger, exit_instruction, ledger_address,
    ConfigState, LedgerState, LEDGER_SIZE,
};
use solana_instruction::Instruction;
use solana_keypair::{read_keypair_file, Keypair};
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_rpc_client_api::config::CommitmentConfig;
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::Transaction;

/// How long one cluster request may take before the settlement operation fails.
const CLUSTER_TIMEOUT: Duration = Duration::from_secs(10);

/// One transaction carries this many `Commit` instructions. Each commit lists
/// six accounts, so this stays well below the legacy 1232-byte limit.
const COMMIT_CHUNK: usize = 8;

/// Local execution is not an L1 settlement proof. When settlement is configured,
/// the receipt says so; the actual on-chain commitment is a separate step.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SettlementStatus {
    NotConfigured,
    Configured,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SettlementInfo {
    pub program: String,
    pub config: String,
    pub pool: String,
    pub authority: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SettlementAccount {
    pub address: String,
    pub lamports: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SettlementCommitResult {
    pub signatures: Vec<String>,
    pub accounts: Vec<SettlementAccount>,
    pub total_committed: u64,
    pub pool_lamports: u64,
    /// Cluster fees paid by the sequencer for this commit, in lamports.
    pub fee: u64,
    pub ledger_rent: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct SettlementExitResult {
    pub signature: String,
    pub wallet: String,
    /// Rollup balance paid from the pool.
    pub lamports: u64,
    /// Rent of the closed ledger, returned to the wallet with the payout.
    pub ledger_rent: u64,
    /// Cluster fee paid by the sequencer.
    pub fee: u64,
    pub wallet_lamports: u64,
    pub total_committed: u64,
    pub pool_lamports: u64,
}

/// Why a settlement request did not reach the cluster.
#[derive(Debug)]
pub(crate) enum SettlementRequestError {
    NotConfigured,
    /// The wallet has no ledger, so it never committed anything.
    NotCommitted,
    AlreadyExited,
    Cluster(String),
}

impl std::fmt::Display for SettlementRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured => write!(formatter, "settlement is not configured"),
            Self::NotCommitted => {
                write!(formatter, "wallet has not committed lamports to the rollup")
            }
            Self::AlreadyExited => write!(formatter, "wallet has already exited"),
            Self::Cluster(reason) => write!(formatter, "cluster: {reason}"),
        }
    }
}

pub(crate) struct Settlement {
    program_id: Pubkey,
    config: Pubkey,
    pool: Pubkey,
    authority: Keypair,
    rpc: RpcClient,
}

#[allow(dead_code)]
impl Settlement {
    /// Reads the sequencer key and checks that the program is deployed and
    /// initialized with that key as its authority.
    pub fn new(cluster_url: &str, program_id: Pubkey, authority_path: &Path) -> Result<Self> {
        let authority = read_keypair_file(authority_path).map_err(|error| {
            anyhow::anyhow!(
                "reading settlement authority {}: {error}",
                authority_path.display()
            )
        })?;
        let (config, _) = settlement_protocol::config_address(&program_id);
        let (pool, _) = settlement_protocol::pool_address(&program_id);
        let settlement = Self {
            program_id,
            config,
            pool,
            authority,
            rpc: RpcClient::new_with_timeout_and_commitment(
                cluster_url,
                CLUSTER_TIMEOUT,
                CommitmentConfig::confirmed(),
            ),
        };
        settlement.verify_on_chain()?;
        Ok(settlement)
    }

    pub fn info(&self) -> SettlementInfo {
        SettlementInfo {
            program: self.program_id.to_string(),
            config: self.config.to_string(),
            pool: self.pool.to_string(),
            authority: self.authority.pubkey().to_string(),
        }
    }

    pub fn program_id(&self) -> Pubkey {
        self.program_id
    }

    pub fn pool(&self) -> Pubkey {
        self.pool
    }

    pub fn ledger_address(&self, wallet: &Pubkey) -> Pubkey {
        ledger_address(&self.program_id, wallet).0
    }

    pub fn ledger_state(&self, wallet: &Pubkey) -> Result<Option<LedgerState>> {
        Ok(self.ledger_states(std::slice::from_ref(wallet))?.remove(0))
    }

    pub fn ledger_account(&self, wallet: &Pubkey) -> Result<Option<(LedgerState, u64)>> {
        let address = ledger_address(&self.program_id, wallet).0;
        let mut accounts = self.rpc.get_multiple_accounts(&[address])?;
        let account = accounts.pop().flatten();
        let Some(account) = account else {
            return Ok(None);
        };
        ensure!(
            account.owner == self.program_id,
            "ledger {} is owned by {}, not the settlement program",
            address,
            account.owner
        );
        let state = decode_ledger(&account.data).context("decoding a settlement ledger")?;
        ensure!(
            state.wallet == *wallet,
            "ledger {} records a different wallet",
            address
        );
        Ok(Some((state, account.lamports)))
    }

    pub fn ledger_rent(&self) -> Result<u64> {
        self.rpc
            .get_minimum_balance_for_rent_exemption(LEDGER_SIZE)
            .context("reading the ledger rent")
    }

    /// Reads several ledgers in one RPC call. A missing account means the wallet
    /// never deposited; an account with the wrong owner or data is a hard error.
    pub fn ledger_states(&self, wallets: &[Pubkey]) -> Result<Vec<Option<LedgerState>>> {
        if wallets.is_empty() {
            return Ok(Vec::new());
        }

        let addresses: Vec<Pubkey> = wallets
            .iter()
            .map(|wallet| ledger_address(&self.program_id, wallet).0)
            .collect();
        let accounts = self
            .rpc
            .get_multiple_accounts(&addresses)
            .context("reading settlement ledgers from the cluster")?;

        wallets
            .iter()
            .zip(accounts)
            .map(|(wallet, account)| {
                let Some(account) = account else {
                    return Ok(None);
                };
                ensure!(
                    account.owner == self.program_id,
                    "ledger {} is owned by {}, not the settlement program",
                    ledger_address(&self.program_id, wallet).0,
                    account.owner
                );
                let state = decode_ledger(&account.data).context("decoding a settlement ledger")?;
                ensure!(
                    state.wallet == *wallet,
                    "ledger {} records a different wallet",
                    ledger_address(&self.program_id, wallet).0
                );
                Ok(Some(state))
            })
            .collect()
    }

    /// Commits absolute balances for the given wallets. `paid_deposits` is the
    /// `deposited` value the caller already included in `balance`; the program
    /// adds any later deposit itself.
    pub fn commit(&self, commitments: &[(Pubkey, u64, u64)]) -> Result<(Vec<Signature>, u64)> {
        if commitments.is_empty() {
            return Ok((Vec::new(), 0));
        }

        let before = self.authority_balance()?;
        let mut signatures = Vec::new();
        for chunk in commitments.chunks(COMMIT_CHUNK) {
            let instructions: Vec<Instruction> = chunk
                .iter()
                .map(|(wallet, balance, paid_deposits)| {
                    commit_instruction(
                        &self.program_id,
                        &self.authority.pubkey(),
                        wallet,
                        *balance,
                        *paid_deposits,
                    )
                })
                .collect();
            signatures.push(self.send(&instructions)?);
        }
        let after = self.authority_balance()?;
        let fee = before
            .checked_sub(after)
            .context("sequencer balance grew while paying commit fees")?;

        Ok((signatures, fee))
    }

    /// Commits the final balance and exits in one transaction, so the amount
    /// paid is exactly the amount the rollup froze.
    pub fn exit(
        &self,
        wallet: &Pubkey,
        balance: u64,
        paid_deposits: u64,
    ) -> Result<(Signature, u64)> {
        let before = self.authority_balance()?;
        let instructions = [
            commit_instruction(
                &self.program_id,
                &self.authority.pubkey(),
                wallet,
                balance,
                paid_deposits,
            ),
            exit_instruction(&self.program_id, &self.authority.pubkey(), wallet),
        ];
        let signature = self.send(&instructions)?;
        let after = self.authority_balance()?;
        let fee = before
            .checked_sub(after)
            .context("sequencer balance grew while paying the exit fee")?;

        Ok((signature, fee))
    }

    pub fn authority_balance(&self) -> Result<u64> {
        self.rpc
            .get_balance(&self.authority.pubkey())
            .context("reading the sequencer's cluster balance")
    }

    pub fn wallet_balance(&self, wallet: &Pubkey) -> Result<u64> {
        self.rpc
            .get_balance(wallet)
            .context("reading the wallet's cluster balance")
    }

    pub fn summary(&self) -> Result<(u64, u64)> {
        let config = self
            .rpc
            .get_account(&self.config)
            .context("reading the settlement config")?;
        let state: ConfigState =
            decode_config(&config.data).context("decoding the settlement config")?;
        let pool = self
            .rpc
            .get_balance(&self.pool)
            .context("reading the settlement pool")?;

        Ok((state.total_committed, pool))
    }

    fn send(&self, instructions: &[Instruction]) -> Result<Signature> {
        let blockhash = self
            .rpc
            .get_latest_blockhash()
            .context("fetching a cluster blockhash")?;
        let transaction = Transaction::new_signed_with_payer(
            instructions,
            Some(&self.authority.pubkey()),
            &[&self.authority],
            blockhash,
        );
        self.rpc
            .send_and_confirm_transaction(&transaction)
            .context("sending a settlement transaction")
    }

    fn verify_on_chain(&self) -> Result<()> {
        let program = self
            .rpc
            .get_account(&self.program_id)
            .with_context(|| format!("settlement program {} is not deployed", self.program_id))?;
        ensure!(
            program.executable,
            "settlement program {} is not executable",
            self.program_id
        );

        let config = self
            .rpc
            .get_account(&self.config)
            .context("settlement config is not initialized; run Initialize first")?;
        let state = decode_config(&config.data).context("decoding the settlement config")?;
        ensure!(
            state.authority == self.authority.pubkey(),
            "the on-chain settlement authority is {}, not {}",
            state.authority,
            self.authority.pubkey()
        );

        let pool = self
            .rpc
            .get_account(&self.pool)
            .context("settlement pool is not initialized; run Initialize first")?;
        ensure!(
            pool.owner == self.program_id && pool.data.is_empty(),
            "settlement pool {} has the wrong owner or data",
            self.pool
        );

        Ok(())
    }
}

impl std::fmt::Debug for Settlement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Settlement")
            .field("program_id", &self.program_id)
            .field("config", &self.config)
            .field("pool", &self.pool)
            .field("authority", &self.authority.pubkey())
            .finish_non_exhaustive()
    }
}

/// Converts a cluster error into the type the HTTP layer understands.
pub(crate) fn cluster_error(error: anyhow::Error) -> SettlementRequestError {
    SettlementRequestError::Cluster(format!("{error:#}"))
}
