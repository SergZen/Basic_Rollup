# Settlement

Settlement connects the rollup's in-memory balances to a Solana cluster. A wallet
deposits lamports on-chain into a program-owned pool; the rollup pulls the
deposited amount as the wallet's starting balance; after execution the sequencer
commits the new balances on-chain; and a wallet can leave the rollup with the
balance it ended up with.

## Architecture

- **On-chain program** (`settlement_program/`, built with `cargo build-sbf`): a single
  upgradeable Anchor 1.2.2 program. It owns three kinds of accounts:
  - `config` (PDA `[config]`): the sequencer's authority pubkey and `total_committed`.
  - `pool` (PDA `[pool]`, no data): holds every deposited lamport.
  - `ledger` (PDA `[ledger, wallet]`): `wallet`, `committed`, `deposited`, `paid_deposits`.
  Instructions and accounts carry Anchor's 8-byte discriminators; account data is
  Borsh-encoded after the discriminator. The program address comes from
  `build.rs`: `cargo xtask settlement` builds it with the pubkey in
  `demo/program.json`, so the checked-in source has no fixed address.
- **Shared wire format** (`settlement_protocol/`): Anchor discriminators, instruction
  builders and account layouts shared by the program and the rollup client. Its
  unit tests recompute each discriminator from the Anchor name and check the
  account layout.
- **Rollup integration** (`rollup_core/src/settle.rs`, `rollupdb.rs`, `sequencer.rs`,
  `frontend.rs`, `main.rs`): a `Settlement` client used when configured.

## Lifecycle

1. **Initialize** (once, by the program's upgrade authority): in one instruction,
   stores the sequencer authority in `config` and creates the empty `pool`. The
   program checks the upgrade authority through the BPF loader's programdata
   account, so only the deployer can choose the authority, and the authority is
   immutable afterwards.
2. **Deposit** (wallet signs): transfers lamports from the wallet into the pool,
   creates/reuses the wallet's ledger, and increments `committed`, `deposited`
   and `total_committed`. The wallet pays its own deposit fee and ledger rent.
3. **Pull** (rollup): the first time the rollup sees a wallet it reads the ledger
   and uses `committed` as the wallet's rollup balance. `credited_deposits` is set
   to the ledger's `deposited`.
4. **Execute** (rollup): ordinary SOL transfers change the in-memory balances.
5. **Commit** (sequencer authority): `POST /settlement/commit` reads every rollup
   account, syncs deposits that arrived after the pull (adding them to the rollup
   balance), and sends one `Commit` per wallet. Each commit sets the ledger's
   `committed` to the rollup balance plus any deposit the rollup has not yet seen,
   so a deposit racing the commit is never dropped. `total_committed` is updated and
   checked against the pool.
6. **Exit** (sequencer authority): `POST /settlement/exit` freezes the wallet in
   the rollup, then atomically commits its final balance and exits. The program pays
   `committed` from the pool to the wallet and closes the ledger, returning its rent.
   The wallet's cluster balance grows by the committed amount plus the ledger rent.

## Accounting

Invariant, checked on every write:

    sum(ledger.committed) == config.total_committed <= pool.lamports()

- Deposits add the same amount to `committed`, `deposited` and `total_committed`,
  and to the pool.
- Commits move a ledger's balance within `total_committed`; late deposits are
  added so they are preserved.
- Exits subtract `committed` from the ledger, `total_committed` and the pool.
- The pool's rent-exempt reserve stays behind when every wallet has left. The rollup
  fee (5000 lamports per signature) is also left in the pool as surplus, because
  no ledger claims it.

## Configuration

Environment variables:

- `ROLLUP_CLUSTER_URL`: Solana RPC URL. Required for settlement.
- `ROLLUP_SETTLEMENT_PROGRAM`: base58 program id.
- `ROLLUP_SETTLEMENT_AUTHORITY`: path to the sequencer's keypair JSON file.
- `ROLLUP_GENESIS`: refused together with settlement, because genesis balances
  are not backed by the pool.
- `ROLLUP_BIND`: HTTP bind address (default `127.0.0.1:8080`).

When settlement is not configured the rollup behaves exactly as before and receipts
report `settlement: "not_configured"`.

## Running it

The instruction tests run on LiteSVM. They build the SBF binary once, load it at
the test program id, and send the same Anchor instructions the rollup client
builds:

```sh
cargo test --manifest-path settlement_program/Cargo.toml
```

They cover `Initialize` and its upgrade-authority check, `Deposit` and ledger
rent, `Commit` including a late deposit, `Exit` and ledger-rent return, and the
refusals: unauthorized commit/exit, exit without a ledger, a second exit and a
commit larger than the pool. The tests need `cargo build-sbf`, but no validator.

The supported end-to-end path is the local-validator proof:

```sh
cargo xtask settlement
```

It needs the Solana CLI (`cargo build-sbf`, `solana-test-validator` and
`solana program deploy`). It builds and deploys the program, initializes it,
deposits into two ledgers, starts the rollup in settlement mode, transfers in the
rollup, commits, exits both wallets, checks the exact balances, fees and rent after
every step, and checks that the refusal cases are rejected; those rejections are
the expected result, not a failure. The README section "Run settlement" has the
full command and the prerequisites.

The proof uses the gitignored keys in `demo/` (`payer.json`, `recipient.json`,
`program.json`, `authority.json`), creating each one on first use. `cargo xtask demo`
creates the same set, so both tasks share one local identity. The validator ledger
is throwaway, so `Initialize` runs on every proof; the key files, program id and
authority stay the same across local runs.

To run the rollup against a program that is already deployed, initialized and
funded by deposits, start it without a genesis file:

```sh
ROLLUP_CLUSTER_URL=http://127.0.0.1:8899 \
ROLLUP_SETTLEMENT_PROGRAM=<program-id> \
ROLLUP_SETTLEMENT_AUTHORITY=/path/to/authority.json \
cargo run -p rollup_core --locked
```

There is no separate CLI for `Initialize` or `Deposit`; the proof performs both.

## Limits and trust assumptions

- The sequencer is trusted. It can commit any balance it reports; proofs are out
  of scope.
- Rollup state is in memory. A restart loses uncommitted changes; the last
  committed on-chain balances survive and can be pulled again. A restart also
  reconciles late deposits, because the rollup balance is taken from `committed`.
- Deposits made after the rollup pulled a wallet are credited at the next commit
  (or exit), but the wallet cannot spend them in the rollup until then.
- A wallet that has not committed anything has no rollup balance and cannot pay.
- Cluster fees for commit and exit are paid by the sequencer authority, so that
  wallets may have zero cluster lamports. The authority must stay funded.
- The HTTP API has no authentication; anyone who can reach the server can trigger
  a commit or an exit. The on-chain program still refuses unauthorized settlement.
- `Initialize` can be bricked if someone sends lamports to the config or pool PDA
  before initialization, because `create_account` requires a zero balance.
- If the sequencer disappears, only the last committed on-chain balances survive
  and exits require the authority key; there is no forced-exit path.

## The nine decisions

1. **How do lamports get committed?** Deposits into a program-owned pool (not wallet
   self-assignment). The wallet's rollup identity stays its own pubkey, it remains
   System-owned, and it can still spend undeposited cluster lamports. Wallet
   software only needs to sign a deposit.
2. **What does the rollup accept?** A wallet without a ledger has no rollup balance
   and cannot pay, but it can receive in the rollup; the sequencer commits such a
   balance later, creating the ledger. This lets earnings leave the rollup.
3. **Balances or differences?** Balances. A commit sets the absolute committed
   balance. Lamports that arrive at the ledger after the pull are added to the
   committed amount on the next commit or exit, so they are preserved.
4. **Between whom are lamports moved?** Between each wallet and a shared pool, not
   wallet to wallet. This lets one wallet leave while the others stay.
5. **Where do an early leaver's lamports come from?** From the shared pool, which
   already holds the deposits of the wallets that paid. The sequencer never lends
   its own funds.
6. **Who is allowed to settle?** The sequencer. `Initialize` records its pubkey in
   `config` after checking the program's upgrade authority, and the authority is
   immutable. Only that key may sign `Commit` and `Exit`.
7. **Who pays the cluster fees?** The wallet pays its own deposit fee. The sequencer
   authority pays commit and exit fees, because wallets may have zero cluster
   lamports and only System-owned accounts can be fee payers.
8. **How does a wallet leave?** The sequencer starts it, signs both `Commit` and
   `Exit` in one transaction, and the rollup freezes the wallet first. At send time
   the rollup balance must already be final.
9. **Sequencer disappears or restarts?** Uncommitted rollup state is lost; the last
   committed on-chain balances survive and can be pulled again. There is no
   forced-exit path and no recovery of in-flight transactions.