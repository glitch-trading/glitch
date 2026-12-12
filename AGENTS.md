# glitch quant

## Objective

glitch is crypto-first. Market data and research include RWAs on crypto venues, including Hyperliquid crypto and RWA perpetuals and Polymarket BTC/ETH/SOL crypto up/down contracts. News and company profiles cover crypto only. Other venues outside crypto and RWA markets are out of scope. The owner expanded the execution scope to Polymarket on 2026-09-17. On 2026-12-07 the owner extended research to newly launched Solana memecoins for paper and offline studies only, built on glitch core. Profitability is a hypothesis until reproducible out-of-sample results include all costs. The public trading product remains retired. Hyperliquid, Polymarket and each EVM chain have separate execution and collateral boundaries.

## Contributor guide

See the [contributor guide](https://github.com/glitch-trading/glitch-docs/blob/main/guide/contributing/index.md) for the repository
map, setup and verification commands, review flow, and change checklists.

## Historical replay

The retired probes and completed prototypes have no callers in the active Core gate. Use the pinned
[hardening tools](https://github.com/glitch-trading/glitch-core/tree/81747f074f3b44630d6cd17af431f955656fde26/tools/hardening)
and [spike sources and results](https://github.com/glitch-trading/glitch-core/tree/81747f074f3b44630d6cd17af431f955656fde26/tools/spikes).

| Archive | Evidence and replay recipes |
| --- | --- |
| Retired product, container, and documentation probes | [Hardening census](https://github.com/glitch-trading/glitch-core/blob/fc8d8cb10dad45334707401ee9241c6a9ea6d1a1/docs/hardening-census.md) |
| Historical parity, sizing, backtest, spot dust, and tick-gap cases | [Hardening ledger](https://github.com/glitch-trading/glitch-core/blob/fc8d8cb10dad45334707401ee9241c6a9ea6d1a1/docs/hardening-ledger.md) and [legacy tests and lock](https://github.com/glitch-trading/glitch-core/tree/79b7b70a3bdc2ae1b57cc28b471e43eaa20df864) |
| Decimal and binding prototypes | [Decimal ADR](https://github.com/glitch-trading/glitch-core/blob/fc8d8cb10dad45334707401ee9241c6a9ea6d1a1/docs/adr/spikes/decimal.md) and [bindings ADR](https://github.com/glitch-trading/glitch-core/blob/fc8d8cb10dad45334707401ee9241c6a9ea6d1a1/docs/adr/spikes/bindings.md) |
| Append-only hardening baselines | [Baseline records](https://github.com/glitch-trading/glitch-core/tree/fc8d8cb10dad45334707401ee9241c6a9ea6d1a1/docs/hardening-baselines) |

Run the linked recipes in a detached worktree at the evidence revision so their relative paths resolve.

```sh
git worktree add --detach ../glitch-hardening fc8d8cb10dad45334707401ee9241c6a9ea6d1a1
```

For legacy reconstructions, extract the named `tools/tests/legacy_*_test.py` from the legacy test pin
and use the ledger's `python-final` inputs. Apply mutations only to temporary exports.
Use the pinned tools and spike sources above to retrieve the exact files removed from the active checkout.

Current coverage includes [hourly paper accounting](crates/glitch-engine/tests/hourly_paper.rs),
[spot dust exclusion](crates/glitch-engine/tests/inventory.rs), [paper sizing](crates/glitch-risk/tests/paper_sizing.rs),
and [tick archive gaps](crates/glitch-collect/tests/tick_archive.rs). The historical tick summary's
receipt and source gap counters belong to the Python report format. The [workspace boundary test](tools/boundary/dependencies_test.py)
checks parity isolation. Run `just parity-verify` for the standalone crate and `just verify-binding-wheel` for the installed wheel.
The [SMT models](tools/hardening/proofs) remain in the checkout for the architecture guide.

## Workflow

1. Preserve existing user changes.
2. Open a GitHub issue in `glitch-trading/glitch-core` before a fix or feature. Record the failure and verification.
3. Write rejection and accounting regression tests before financial behavior changes.
4. Review signing, orders, risk and credentials with the audit skill.
5. Update regression tests and relevant golden fixtures in the same PR as Rust accounting or risk changes. Assign a new engine ID for an accounting behavior change.
6. Follow the [verification and review workflow](https://github.com/glitch-trading/glitch-docs/blob/main/guide/contributing/review.md). Commit, push, deploy and remote repository changes require explicit instructions.

Any behavior or interface change must update the matching page under `guide/` in [glitch-docs](https://github.com/glitch-trading/glitch-docs) in a paired PR.

### Direct-to-main exception

For `glitch-trading/glitch-core`, direct commits and non-force pushes to `main` are permitted when the owner explicitly requests the respective action. Otherwise use a feature branch and pull request. This repository-specific exception overrides inherited branch-only guidance; verification, secret exclusion and the prohibition on force-pushing shared history still apply.

## Trading invariants

- Hyperliquid execution remains native perpetuals only. Polymarket is separately scoped to verified BTC/ETH/SOL up/down contracts. [EVM MEV research](https://github.com/glitch-trading/glitch-docs/blob/main/guide/adr/mev-execution-scope.md) covers atomic on-chain transactions within one chain at a time. Paper and unsigned shadow are the ceiling until separate per-chain, per-strategy approval under the phased execution ADR.
- Reject any EVM chain without a validated profile and any block outside its validity window. Never apply Ethereum defaults to an unknown chain. Every simulated, submitted and landed record carries the profile hash used to price it.
- EVM wei amounts use checked `U256` or `u128` arithmetic. Never use floats on bid, gas or profit paths. Keep simulated profit, bid, gas billed and realized profit in separate fields. Never sum simulated and realized profit.
- An unknown EVM send locks its lane until reconciled. Never resend blindly. A fork switch atomically closes the chain's submission gate. Reopen only after pinned recovery.
- EVM keys are environment-only and isolated by chain, network and lane kind (taker, maker/update, maintenance). Only the matching EVM executor may read them. Hyperliquid and Polymarket credentials stay outside the EVM executor. Tests and verification never sign or submit EVM transactions.
- Solana memecoin studies reject unknown or stale data and keep dead, rugged, and vanished tokens in the study census. Use only evidence available at decision time. Model pool depth, slippage, and fees explicitly. Quote touches never establish fills. Live eligibility stays `false`.
- Solana public collection honors source rate limits and stops on the first HTTP 429 or request-budget exhaustion. Paid data requires owner approval.
- Commands are read-only or paper by default. Tests and verification never submit orders.
- The SDK signer reads credentials from the environment. At the owner's request, the ignored local `state/wallet.json` can also hold a replacement key, but public research commands do not use it to sign. This file must have mode 0600; examples have empty keys. Never print credentials or signed payloads.
- Use `Decimal` for price, size and exposure. Convert at the SDK boundary only after exact round-trip checks.
- Reject unknown assets, stale data, malformed responses, invalid precision, uncertain order state and missing limits.
- Every submission passes risk. A reduce-only exit must reduce exposure and cannot flip it.
- Persist intent before submission. A timeout is unknown; reconcile client ID rather than resend.
- One process and dedicated API wallet per account. The exchange is account truth.
- Decisions use only data available at the decision timestamp. Fees, slippage and funding are explicit.
- History already inspected cannot become an untouched holdout again. Keep all trial results, including failures. Freeze candidate lists and screening thresholds before evaluation; require new prospective data before claiming consistency beyond the historical sample.
- The objective is positive long-run net expectancy with measured uncertainty and drawdown risk, not every trade or period winning. Preserve existing frozen gate results; a revised research objective requires a new declaration, never relabeling a rejected study.
- Whale leaderboards are selected historical outcomes, not strategy proofs. Preserve zero-volume winners, missing/censored history, unrealized exposure and unknown hedges. Maker fills alone do not establish spread capture; leader fills are not executable follower prices. Use public historical Polymarket archives without accessing blocked live APIs.
- Fill count is not bet count. Same-timestamp trade IDs do not establish execution order; inventory discontinuities inside such groups may be ordering artifacts. Report fill and funding coverage separately. Known spot dust conversions stay excluded from perpetual PnL.
- Pair research must stay read-only. Its bounded collection stops on the first HTTP 429 or request-budget exhaustion; `--replay` never queries Hyperliquid. Keep failed runs, and do not retune parameters against inspected reports.
- Published-rule replications must name every adaptation and retain unavailable trials. A high win rate or positive total cannot override a failed chronological or cost gate.
- Carry research is a separate mechanism study, not a pass of the 30-trade directional-strategy gate. Spot gains cannot rescue perpetual collateral. Fee-token inventory and oracle funding proxies must remain visible limitations, and live eligibility stays false.
- Unit spot tickers are not token identities. Require the official token ID and USDC token-0 pair; equal quantities do not remove wrapper custody, redemption or depeg risk.
- Daily IBS ranks completed UTC days only. Preflight both legs, count a daily pair once, include all daily close/reopen costs, and never treat reused history as an untouched holdout.
- Tick capture completion is a runtime/protocol condition, not proof of continuous usable coverage. Preserve failed recordings. Review receipt/source gaps offline; quote touches never prove maker fills. Freeze collector source during a recording.
- Bound capture duration by both wall and monotonic clocks. Host suspension can pause monotonic time; report clock divergence and never hide silent periods behind short reconnect intervals. Trade sides use `B`/`A`, and fast book messages/acknowledgements carry explicit speed fields.
- Changed code hashes invalidate earlier studies under current code. Preserve their declarations and results; use frozen original source for replay or a new directory for a new study. Never restamp old hashes.
- Current HIP-3 growth-mode discounts do not prove historical fee regimes. Require dated authoritative evidence before applying discounts across a cached window; missing activation times stay unknown.
- Polymarket keys are environment-only and separate from Hyperliquid credentials. Never bridge, approve allowances, deploy wallets or transfer funds implicitly. SDK convenience order methods can submit approvals and retry; do not use them.
- Honor geographic restrictions. HTTP 451 or blocked/unknown geographic eligibility stops live access; never change endpoint, proxy or location to work around it. This environment returned 451 during the first Polymarket discovery probe.
- Bind every outcome token to its exact condition and rules. Current 5m/15m/4h Chainlink TWAP contracts and hourly Binance-candle contracts are different payoff definitions. A perpetual price is not a binary probability or a guaranteed hedge.
- Complete-set and cross-contract candidates require executable depth, current nonlinear fees and matched payoff rules. Separate orders are not atomic. Pending/unknown legs consume risk budget. Never equate matched status with final settlement.
- Incremental entries use capped equal-size tranches after a fresh conservative probability edge. No martingale or adding merely because a position lost value. Synthetic scenarios prove accounting only, never profitability.
- Money paths use exact decimals and explicit rounding. No `f32` or `f64` in money paths. Validate integer ticks and lots at venue boundaries.
- The study registry and evidence ledgers are append-only.
- Frozen legacy code is never edited.
- Research, bindings and the viewer must stay independent of execution, signing, order journals and outbound network code. Public collectors must stay independent of execution, signing and credentials. `glitch-chain` is pure. `glitch-mev` may read via `glitch-feeds` and stays independent of execution, signing, credentials and execution journals.

## Code and tests

Use Rust for the deterministic core, accounting, risk, data, evidence storage, runner, public collection, operator CLI, and execution. Use Python for strategy testing, research techniques, notebooks, plotting, and thin bindings. Use the rustup pin in `rust-toolchain.toml` and Python 3.12+ with the CI-pinned `uv`, Ruff, strict mypy, and pytest. Prefer the standard libraries and workspace crates. Follow the [approved dependency allowlist](https://github.com/glitch-trading/glitch-docs/blob/main/guide/contributing/rust.md#dependency-allowlist-v1) and record an owner decision in an issue before adding an unlisted dependency or a new dependency to a money-path crate.

Use typed Python signatures and small dataclasses. Co-locate Python tests as `*_test.py`. Mock only network edges. JSON/config schemas reject unknown fields. No silent exception handlers or implicit financial defaults.

## Scope boundaries

Issue #797 records the 2026-12-11 owner decision to build private, manual
operator execution for native perpetual orders and browser-wallet EVM swaps
under hard server limits. This replaces strategy phase promotion for those
manual orders. The [manual execution boundary](https://github.com/glitch-trading/glitch-docs/blob/main/guide/adr/phased-execution.md#manual-operator-execution)
requires an isolated executor, operator authentication with a passkey, and a
pre-live audit. Centralized exchange integrations are paused. Wallet swaps are
separate from EVM MEV strategies and their existing phase gates.

A static public landing page is allowed. No other public webapp, customer auth, billing, waitlist or generic multi-venue router. On 2026-12-10 the owner allowed a block canvas in the research dashboard's strategy editor (issue #779). It compiles to and from the paper strategy's Python and has no execution path. The landing page has no order submission, wallet access, signing or outbound calls. Polymarket crypto up/down and per-chain EVM scope leave the retired product closed. Cross-chain atomic arbitrage and netting, hedging an EVM bundle against a perpetual position, and a shared key store are out of scope.

Solana memecoin research uses read-only public data and offline paper simulation. It has no execution, wallet access, keys, signing, swap or transaction building, or RPC write methods. Build only on `glitch-collect`, `glitch-data`, `glitch-num`, `glitch-engine`, `glitch-risk`, `glitch-store`, `glitch-lab`, and `glitch-py`. Exclude external bots, trading frameworks, signal providers, copied strategy code, and new third-party trading SDKs. Use Rust for core code and Python for strategy testing under ADR #161. Live execution requires a separate owner decision and audit.

Research results viewer: the owner allows a local, read-only viewer and static reports for the research framework (issues #128 and #157). It binds to loopback or an explicitly chosen tailnet address and has no authentication, accounts, order submission, wallet access, signing or outbound calls. The Rust viewer must stay isolated from execution, signing, and wallet reads. Only the owner may unseal holdouts, which remain permanently ineligible for reuse as unseen evidence. It is not the retired webapp and is not permission to restore it. Do not restore archived code without a concrete need and a GitHub issue.

## Nightly research loop

- Follow the [research loop](https://github.com/glitch-trading/glitch-docs/blob/main/guide/research/loop.md) and [agent constitution](https://github.com/glitch-trading/glitch-research/blob/main/agents/constitution.md). This loop is paper only and live eligibility stays `false`.
- N counts every attempt, including failures and dead ends. Keep the complete append-only record, and retain every survivor with its whole record in the shared registry.
- A zero-approval night is success. Only the owner can promote a survivor to paper-forward.
- Never inspect the sealed holdout outside the gate. Only the owner can authorize unsealing.
