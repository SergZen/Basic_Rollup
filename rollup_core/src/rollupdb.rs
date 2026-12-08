use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    str::FromStr,
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use solana_account::{AccountSharedData, ReadableAccount, WritableAccount};
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_sdk_ids::{native_loader, system_program};
use solana_signature::Signature;
use solana_svm_callback::{InvokeContextCallback, TransactionProcessingCallback};
use solana_transaction::versioned::TransactionVersion;

use crate::settle::{
    cluster_error, Settlement, SettlementCommitResult, SettlementExitResult,
    SettlementRequestError, SettlementStatus,
};

/// How long one cluster request may take before the submission is refused.
const CLUSTER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Genesis {
    accounts: Vec<GenesisAccount>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GenesisAccount {
    address: String,
    lamports: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TransactionReceipt {
    pub signature: String,
    /// `"legacy"`, `0` or `1`, as Solana RPC reports it.
    pub version: TransactionVersion,
    pub status: ExecutionStatus,
    /// Why execution failed; absent on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Lamports charged to the fee payer, including any priority fee.
    pub fee: u64,
    pub compute_units_consumed: u64,
    pub settlement: SettlementStatus,
    /// Base64 of the serialized transaction, as it was submitted.
    pub sol_transaction: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExecutionStatus {
    Executed,
    /// Landed and paid its fee, but execution failed and its changes were undone.
    Failed,
}

#[derive(Serialize)]
pub(crate) struct AccountBalance {
    pub address: String,
    pub lamports: u64,
}

/// The sequencer exclusively owns the in-memory application state and receipts.
pub(crate) struct RollupDB {
    accounts: HashMap<Pubkey, AccountSharedData>,
    transactions: HashMap<Signature, TransactionReceipt>,
    /// The Solana cluster that accounts are pulled from on first use, when configured.
    cluster: Option<RpcClient>,
    /// Addresses the rollup has taken ownership of. They are never pulled again, so a
    /// cluster balance cannot come back after the rollup spent or removed it.
    resolved: HashSet<Pubkey>,
    /// The on-chain program and the key allowed to commit and exit, when configured.
    settlement: Option<Settlement>,
    /// For each settlement wallet, the ledger's `deposited` value already included
    /// in the rollup balance. Deposits above it arrived after the pull and are
    /// credited by the next commit or exit.
    credited_deposits: HashMap<Pubkey, u64>,
    /// Wallets that left through `Exit`; a second exit is refused until a new
    /// balance appears in the rollup.
    exited: HashSet<Pubkey>,
}

impl RollupDB {
    /// Starts with the System program alone. Every other account comes from genesis,
    /// from the cluster at `cluster_url`, or from a settlement ledger.
    pub fn new(cluster_url: Option<&str>, settlement: Option<Settlement>) -> Self {
        let mut system = AccountSharedData::empty(1, &native_loader::id());
        system.set_executable(true);

        Self {
            accounts: HashMap::from([(system_program::id(), system)]),
            transactions: HashMap::new(),
            cluster: cluster_url.map(|url| RpcClient::new_with_timeout(url, CLUSTER_TIMEOUT)),
            resolved: HashSet::from([system_program::id()]),
            settlement,
            credited_deposits: HashMap::new(),
            exited: HashSet::new(),
        }
    }

    // Agave: `Bank::process_genesis_config`
    // https://github.com/anza-xyz/agave/blob/v4.4.1/runtime/src/bank.rs#L3356

    /// Seeds the account state the way a validator builds its first bank from
    /// `genesis.bin`. A genesis account takes precedence over the cluster's copy.
    pub fn load_genesis(&mut self, path: &Path) -> Result<()> {
        let contents = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let genesis: Genesis =
            serde_json::from_slice(&contents).context("parsing genesis accounts")?;
        ensure!(
            !genesis.accounts.is_empty(),
            "genesis must contain at least one funded demo account"
        );

        let mut total_lamports = 0_u64;
        for account in genesis.accounts {
            let address = Pubkey::from_str(&account.address).context("invalid genesis address")?;
            ensure!(
                address != system_program::id(),
                "genesis cannot replace the System program"
            );
            total_lamports = total_lamports
                .checked_add(account.lamports)
                .context("genesis lamport supply exceeds u64")?;
            ensure!(
                self.resolved.insert(address),
                "duplicate genesis account {address}"
            );
            let data = AccountSharedData::empty(account.lamports, &system_program::id());
            self.accounts.insert(address, data);
        }

        Ok(())
    }

    /// Copies the accounts the rollup has not seen yet from the cluster, as they are at
    /// this moment. From then on the rollup reads and changes only its own copy.
    pub fn pull<'a>(&mut self, addresses: impl IntoIterator<Item = &'a Pubkey>) -> Result<()> {
        if let Some(settlement) = self.settlement.as_ref() {
            // In settlement mode the ledger, not the wallet's cluster account, is the
            // rollup balance. An address without an account is read again, so a wallet
            // that deposits after the rollup first saw it can still enter.
            let unseen: Vec<Pubkey> = addresses
                .into_iter()
                .filter(|address| {
                    **address != system_program::id() && !self.accounts.contains_key(*address)
                })
                .copied()
                .collect();
            if unseen.is_empty() {
                return Ok(());
            }

            log::info!("reading {} settlement ledger(s)", unseen.len());
            let ledgers = settlement.ledger_states(&unseen)?;
            for (address, ledger) in unseen.into_iter().zip(ledgers) {
                let Some(ledger) = ledger else {
                    continue;
                };
                self.credited_deposits.insert(address, ledger.deposited);
                if ledger.committed > 0 {
                    self.accounts.insert(
                        address,
                        AccountSharedData::empty(ledger.committed, &system_program::id()),
                    );
                    self.exited.remove(&address);
                }
            }
            return Ok(());
        }

        let Some(cluster) = &self.cluster else {
            return Ok(());
        };
        let unseen: Vec<Pubkey> = addresses
            .into_iter()
            .filter(|address| !self.resolved.contains(*address))
            .copied()
            .collect();
        if unseen.is_empty() {
            return Ok(());
        }

        log::info!("pulling {} account(s) from the cluster", unseen.len());
        // One request is enough: a transaction locks at most 64 accounts, the RPC takes 100.
        let pulled = cluster
            .get_multiple_accounts(&unseen)
            .context("pulling accounts from the cluster")?;
        for (address, account) in unseen.into_iter().zip(pulled) {
            // An address without an account on the cluster is resolved too: it is new.
            if let Some(account) = account {
                self.accounts.insert(address, account.into());
            }
            self.resolved.insert(address);
        }

        Ok(())
    }

    pub fn transaction(&self, signature: &Signature) -> Option<TransactionReceipt> {
        self.transactions.get(signature).cloned()
    }

    pub fn balance(&self, address: &Pubkey) -> Option<AccountBalance> {
        self.accounts.get(address).map(|account| AccountBalance {
            address: address.to_string(),
            lamports: account.lamports(),
        })
    }

    pub fn settlement_status(&self) -> SettlementStatus {
        if self.settlement.is_some() {
            SettlementStatus::Configured
        } else {
            SettlementStatus::NotConfigured
        }
    }

    pub fn settlement_commit(&mut self) -> Result<SettlementCommitResult, SettlementRequestError> {
        let settlement = match self.settlement.as_ref() {
            Some(s) => s,
            None => return Err(SettlementRequestError::NotConfigured),
        };

        let wallets: Vec<Pubkey> = self
            .accounts
            .keys()
            .filter(|address| **address != system_program::id())
            .copied()
            .collect();

        if wallets.is_empty() {
            let (total_committed, pool_lamports) = settlement.summary().map_err(cluster_error)?;
            return Ok(SettlementCommitResult {
                signatures: Vec::new(),
                accounts: Vec::new(),
                total_committed,
                pool_lamports,
                fee: 0,
                ledger_rent: 0,
            });
        }

        let ledgers = settlement.ledger_states(&wallets).map_err(cluster_error)?;
        let mut missing = 0_usize;
        for (wallet, ledger) in wallets.iter().zip(ledgers.iter()) {
            let credited = self.credited_deposits.get(wallet).copied().unwrap_or(0);
            if let Some(ledger) = ledger {
                if ledger.deposited > credited {
                    let delta = ledger.deposited - credited;
                    let account = self.accounts.get_mut(wallet).expect("wallet present");
                    let new_balance = account.lamports().checked_add(delta).ok_or_else(|| {
                        SettlementRequestError::Cluster("lamport overflow".into())
                    })?;
                    account.set_lamports(new_balance);
                    self.credited_deposits.insert(*wallet, ledger.deposited);
                }
            } else {
                missing += 1;
            }
        }

        // Commit wallets whose balance decreased first, so the shared pool is
        // never asked to cover a gain before the corresponding loss is recorded.
        let mut ordered: Vec<(Pubkey, u64, u64, u64)> = wallets
            .iter()
            .zip(ledgers.iter())
            .map(|(wallet, ledger)| {
                let balance = self.accounts.get(wallet).map(|a| a.lamports()).unwrap_or(0);
                let paid = self.credited_deposits.get(wallet).copied().unwrap_or(0);
                let old_committed = ledger.as_ref().map(|l| l.committed).unwrap_or(0);
                (*wallet, balance, paid, old_committed)
            })
            .collect();
        ordered.sort_by_key(|entry| entry.1 as i128 - entry.3 as i128);

        let commitments: Vec<(Pubkey, u64, u64)> =
            ordered.iter().map(|e| (e.0, e.1, e.2)).collect();

        let (signatures, authority_delta) =
            settlement.commit(&commitments).map_err(cluster_error)?;
        let ledger_rent = missing as u64 * settlement.ledger_rent().map_err(cluster_error)?;
        let fee = authority_delta.saturating_sub(ledger_rent);
        let (total_committed, pool_lamports) = settlement.summary().map_err(cluster_error)?;
        let accounts = commitments
            .iter()
            .map(|(wallet, balance, _)| crate::settle::SettlementAccount {
                address: wallet.to_string(),
                lamports: *balance,
            })
            .collect();

        Ok(SettlementCommitResult {
            signatures: signatures.iter().map(ToString::to_string).collect(),
            accounts,
            total_committed,
            pool_lamports,
            fee,
            ledger_rent,
        })
    }

    pub fn settlement_exit(
        &mut self,
        wallet: &Pubkey,
    ) -> Result<SettlementExitResult, SettlementRequestError> {
        self.pull(std::slice::from_ref(wallet))
            .map_err(cluster_error)?;
        if self.exited.contains(wallet) {
            return Err(SettlementRequestError::AlreadyExited);
        }

        let settlement = match self.settlement.as_ref() {
            Some(s) => s,
            None => return Err(SettlementRequestError::NotConfigured),
        };

        let (ledger_state, ledger_rent) =
            match settlement.ledger_account(wallet).map_err(cluster_error)? {
                Some((state, lamports)) => (Some(state), lamports),
                None => (None, settlement.ledger_rent().map_err(cluster_error)?),
            };

        let credited = self.credited_deposits.get(wallet).copied().unwrap_or(0);
        let (balance, paid) = if let Some(ledger) = ledger_state {
            let base = self.accounts.get(wallet).map(|a| a.lamports()).unwrap_or(0);
            let delta = ledger.deposited.saturating_sub(credited);
            (base.checked_add(delta).unwrap_or(base), ledger.deposited)
        } else {
            let base = self.accounts.get(wallet).map(|a| a.lamports()).unwrap_or(0);
            if base == 0 {
                return Err(SettlementRequestError::NotCommitted);
            }
            (base, credited)
        };

        if ledger_state.is_none() && balance == 0 {
            return Err(SettlementRequestError::NotCommitted);
        }

        let ledger_existed = ledger_state.is_some();
        let (signature, authority_delta) = settlement
            .exit(wallet, balance, paid)
            .map_err(cluster_error)?;
        let fee = if ledger_existed {
            authority_delta
        } else {
            authority_delta.saturating_sub(ledger_rent)
        };

        let wallet_lamports = settlement.wallet_balance(wallet).map_err(cluster_error)?;
        let (total_committed, pool_lamports) = settlement.summary().map_err(cluster_error)?;
        self.accounts.remove(wallet);
        self.credited_deposits.remove(wallet);
        self.exited.insert(*wallet);

        Ok(SettlementExitResult {
            signature: signature.to_string(),
            wallet: wallet.to_string(),
            lamports: balance,
            ledger_rent,
            fee,
            wallet_lamports,
            total_committed,
            pool_lamports,
        })
    }

    // Agave: `Accounts::store_accounts`, writes a committed batch to the accounts database
    // https://github.com/anza-xyz/agave/blob/v4.4.1/accounts-db/src/accounts.rs#L509
    pub fn commit(
        &mut self,
        signature: Signature,
        receipt: TransactionReceipt,
        accounts: impl IntoIterator<Item = (Pubkey, AccountSharedData)>,
    ) {
        for (address, account) in accounts {
            // An account left without lamports no longer exists, as on Mainnet.
            if account.lamports() == 0 {
                self.accounts.remove(&address);
            } else {
                self.accounts.insert(address, account);
                // A transfer that pays an exited wallet reopens it in the rollup.
                self.exited.remove(&address);
            }
        }

        self.transactions.insert(signature, receipt);
    }
}

// The SVM asks for each account of a transaction through this callback.
// Agave: `AccountLoader::do_load`, the caller inside the SVM
// https://github.com/anza-xyz/agave/blob/v4.4.1/svm/src/account_loader.rs#L279
// Agave: `impl TransactionProcessingCallback for Bank`, the validator's answer
// https://github.com/anza-xyz/agave/blob/v4.4.1/runtime/src/bank.rs#L6987
impl TransactionProcessingCallback for RollupDB {
    fn get_account_shared_data(&self, pubkey: &Pubkey) -> Option<AccountSharedData> {
        self.accounts.get(pubkey).cloned()
    }
}

impl InvokeContextCallback for RollupDB {}
