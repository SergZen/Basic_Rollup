//! Basic Rollup settlement program, written with Anchor.
//!
//! One program-owned `pool` holds every lamport deposited into the rollup. Each
//! wallet has a `ledger` PDA recording its committed balance. The sequencer,
//! named once in the `config` PDA, is the only key that may move a ledger
//! balance or release it from the pool.
//!
//! Accounting invariant, checked on every write:
//!
//! ```text
//! sum(ledger.committed) == config.total_committed <= pool.lamports()
//! ```
//!
//! Deposits add to both sides, commits move a ledger's balance within the
//! total, and exits subtract the same amount from the ledger, the total and the
//! pool. The pool's rent-exempt reserve is never part of `total_committed`, so
//! it stays behind when every wallet has left.
//!
//! The program address is not hard-coded in the source: `build.rs` writes the
//! `declare_id!` for each build. `cargo xtask settlement` passes the address of
//! `demo/program.json`, while a plain `cargo test` uses a local placeholder.
//! Anchor records the address in `crate::ID`; the runtime program id and the
//! build-time id must match, exactly as in a normal Anchor deployment.

#![allow(unexpected_cfgs)]

use anchor_lang::prelude::*;

include!(concat!(env!("OUT_DIR"), "/program_id.rs"));

pub const CONFIG_SEED: &[u8] = b"config";
pub const POOL_SEED: &[u8] = b"pool";
pub const LEDGER_SEED: &[u8] = b"ledger";

/// Anchor discriminator, authority and `total_committed`.
pub const CONFIG_SPACE: usize = 8 + 32 + 8;
/// Anchor discriminator, wallet, committed, deposited and paid deposits.
pub const LEDGER_SPACE: usize = 8 + 32 + 8 + 8 + 8;

#[account]
pub struct Config {
    /// The only key allowed to sign `Commit` and `Exit`.
    pub authority: Pubkey,
    /// Sum of every ledger's committed balance.
    pub total_committed: u64,
}

#[account]
pub struct Ledger {
    pub wallet: Pubkey,
    pub committed: u64,
    /// Every lamport this wallet has deposited.
    pub deposited: u64,
    /// The `deposited` value already included in `committed`.
    pub paid_deposits: u64,
}

#[error_code]
pub enum SettlementError {
    #[msg("the deposit amount must be greater than zero")]
    InvalidAmount,
    #[msg("paid deposits are outside this ledger's deposit range")]
    InvalidDeposits,
    #[msg("the ledger belongs to a different wallet")]
    InvalidLedger,
    #[msg("settlement arithmetic overflowed")]
    Overflow,
    #[msg("the pool does not back the committed total")]
    InsufficientPool,
}

#[program]
pub mod settlement_program {
    use super::*;

    /// Creates `config` and `pool` and records the signer as the sequencer.
    ///
    /// Anchor checks that the signer is the program's upgrade authority, so
    /// only the deployer can choose who settles. The authority is immutable
    /// afterwards because no instruction changes it.
    pub fn initialize(ctx: Context<Initialize>) -> Result<()> {
        let config = &mut ctx.accounts.config;
        config.authority = ctx.accounts.authority.key();
        config.total_committed = 0;
        Ok(())
    }

    /// Moves `amount` from the wallet into the pool and credits its ledger.
    pub fn deposit(ctx: Context<Deposit>, amount: u64) -> Result<()> {
        require!(amount > 0, SettlementError::InvalidAmount);

        let ledger = &mut ctx.accounts.ledger;
        ledger.wallet = ctx.accounts.wallet.key();
        let committed = ledger
            .committed
            .checked_add(amount)
            .ok_or(SettlementError::Overflow)?;
        let deposited = ledger
            .deposited
            .checked_add(amount)
            .ok_or(SettlementError::Overflow)?;
        let total = ctx
            .accounts
            .config
            .total_committed
            .checked_add(amount)
            .ok_or(SettlementError::Overflow)?;

        anchor_lang::system_program::transfer(
            CpiContext::new(
                ctx.accounts.system_program.key(),
                anchor_lang::system_program::Transfer {
                    from: ctx.accounts.wallet.to_account_info(),
                    to: ctx.accounts.pool.to_account_info(),
                },
            ),
            amount,
        )?;
        require!(
            total <= ctx.accounts.pool.to_account_info().lamports(),
            SettlementError::InsufficientPool
        );

        ledger.committed = committed;
        ledger.deposited = deposited;
        ctx.accounts.config.total_committed = total;
        Ok(())
    }

    /// Sets the wallet's absolute committed balance.
    ///
    /// `paid_deposits` is the `deposited` value already included in `balance`;
    /// any deposit above it is added by the program, so a deposit racing the
    /// commit is not lost.
    pub fn commit(ctx: Context<Commit>, balance: u64, paid_deposits: u64) -> Result<()> {
        let ledger = &mut ctx.accounts.ledger;
        let wallet = ctx.accounts.wallet.key();
        if ledger.wallet == Pubkey::default() {
            ledger.wallet = wallet;
        }
        require!(ledger.wallet == wallet, SettlementError::InvalidLedger);

        require!(
            paid_deposits >= ledger.paid_deposits && paid_deposits <= ledger.deposited,
            SettlementError::InvalidDeposits
        );

        let uncredited = ledger
            .deposited
            .checked_sub(paid_deposits)
            .ok_or(SettlementError::Overflow)?;
        let committed = balance
            .checked_add(uncredited)
            .ok_or(SettlementError::Overflow)?;
        let total = ctx
            .accounts
            .config
            .total_committed
            .checked_sub(ledger.committed)
            .ok_or(SettlementError::Overflow)?
            .checked_add(committed)
            .ok_or(SettlementError::Overflow)?;
        require!(
            total <= ctx.accounts.pool.to_account_info().lamports(),
            SettlementError::InsufficientPool
        );

        ledger.committed = committed;
        ledger.paid_deposits = paid_deposits;
        ctx.accounts.config.total_committed = total;
        Ok(())
    }

    /// Pays the wallet's committed balance from the pool and closes its ledger.
    ///
    /// Anchor's `close = wallet` returns the ledger's rent to the wallet, so a
    /// deposit is fee-neutral apart from transaction fees.
    pub fn exit(ctx: Context<Exit>) -> Result<()> {
        let ledger = &ctx.accounts.ledger;
        require!(
            ledger.wallet == ctx.accounts.wallet.key(),
            SettlementError::InvalidLedger
        );

        let payout = ledger.committed;
        let total = ctx
            .accounts
            .config
            .total_committed
            .checked_sub(payout)
            .ok_or(SettlementError::Overflow)?;
        require!(
            ctx.accounts.pool.to_account_info().lamports() >= payout,
            SettlementError::InsufficientPool
        );

        ctx.accounts.pool.sub_lamports(payout)?;
        ctx.accounts.wallet.add_lamports(payout)?;
        ctx.accounts.config.total_committed = total;
        Ok(())
    }
}

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(
        init,
        payer = authority,
        space = CONFIG_SPACE,
        seeds = [CONFIG_SEED],
        bump,
    )]
    pub config: Account<'info, Config>,
    #[account(
        init,
        payer = authority,
        space = 0,
        seeds = [POOL_SEED],
        bump,
    )]
    pub pool: UncheckedAccount<'info>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()))]
    pub program: Program<'info, crate::program::SettlementProgram>,
    #[account(constraint = program_data.upgrade_authority_address == Some(authority.key()))]
    pub program_data: Account<'info, ProgramData>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Deposit<'info> {
    #[account(mut)]
    pub wallet: Signer<'info>,
    #[account(
        init_if_needed,
        payer = wallet,
        space = LEDGER_SPACE,
        seeds = [LEDGER_SEED, wallet.key().as_ref()],
        bump,
    )]
    pub ledger: Account<'info, Ledger>,
    #[account(mut, owner = crate::ID, seeds = [POOL_SEED], bump)]
    pub pool: UncheckedAccount<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Commit<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(mut, has_one = authority, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(owner = crate::ID, seeds = [POOL_SEED], bump)]
    pub pool: UncheckedAccount<'info>,
    /// CHECK: the ledger PDA is derived from this wallet, and the ledger checks
    /// the wallet recorded in its own data.
    pub wallet: UncheckedAccount<'info>,
    #[account(
        init_if_needed,
        payer = authority,
        space = LEDGER_SPACE,
        seeds = [LEDGER_SEED, wallet.key().as_ref()],
        bump,
    )]
    pub ledger: Account<'info, Ledger>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Exit<'info> {
    #[account(mut)]
    pub authority: Signer<'info>,
    #[account(mut, has_one = authority, seeds = [CONFIG_SEED], bump)]
    pub config: Account<'info, Config>,
    #[account(mut, owner = crate::ID, seeds = [POOL_SEED], bump)]
    pub pool: UncheckedAccount<'info>,
    #[account(mut)]
    pub wallet: UncheckedAccount<'info>,
    #[account(
        mut,
        close = wallet,
        seeds = [LEDGER_SEED, wallet.key().as_ref()],
        bump,
    )]
    pub ledger: Account<'info, Ledger>,
}
