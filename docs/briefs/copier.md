# Trade copier (roadmap 14): how it builds on account groups

Status: design note, nothing here is built. Written with group order entry (roadmap 6, paper),
which is the seam the copier extends.

## What exists after roadmap 6

- **Groups** (`lines_trading::group`, `core/groups.rs`; decision 0006): a name and member
  accounts in order, saved in the trading file. They carry no rules of their own.
- **Group orders** (`Command::GroupPlace { group, order }`): one `PlaceOrder` or
  `PlaceBracket` per member, each with its own internal command id, handled as if sent alone.
  Each member's risk limits, prop rules, guardrails, rate limits and bracket mode check its own
  order. A refused member is named in `Event::GroupCommand` and the rest proceed.
- **Member sizes** (`AccountGroup::sizing`, `MemberSize { num, den }`): an optional per-member
  ratio, 1:1 when absent. A member's quantity is the order's × num / den, exact. A size that
  isn't a whole number of contracts refuses that member, never rounds (decision 0002). Saved as
  an optional field; no UI or command sets it yet.
- **Origin** (`TradingCore::group_command_of(order)`): every member order, bracket exits
  included, maps to the group command that placed it, while the core holds the order.
  `Event::GroupCommand` carries the same mapping (each member's command id and order ids).

## What the copier adds

1. **Leader and followers.** A group gains an optional `leader: AccountId`. A copy group is
   then "whatever the leader does, the followers do", rather than "one click, every member".
   The trigger is the leader's own order events (`Event::Order`, `Event::Fill`), not a pane
   click. A `CopyGroup` setting decides whether a follower copies the leader's orders
   (working orders mirrored) or only its fills (market orders after each leader fill).
2. **Follower ratios** use `MemberSize` as is: 1:2 is half size, 3:1 is triple. The copier
   UI is where the "Copy ratio" column from the approved groups mock lands.
3. **Contract mapping** (NQ → MNQ, ES → MES): a per-follower `ContractMap` from the leader's
   product to the follower's, with the size scaled by the products' micro relation
   (`Product::micro_units`). The ratio and the mapping compose: NQ 1 → MNQ 10 at 1:1 exposure.
   An unmapped product refuses that follower, never guesses.
4. **Per-follower rule checks** come free: each follower's copy is its own command through the
   core, so its prop rules, risk limits and guardrails refuse it alone, exactly as group orders
   do now. A follower past its daily loss stops copying; the leader never notices.
5. **Drift detection.** For each copy group, compare the leader's position × ratio (mapped)
   with each follower's position per contract. Any difference is drift. Show it on the group's
   row ("Eval 2: flat, leader long 2") with a one-press "Match leader" that sends the follower
   the order closing the gap, through the same per-member checks. `group_command_of` ties each
   follower order to the leader action that caused it, so the drift view can say which copy
   failed (refused, rejected, partly filled). Persisting that map (today it lives only in
   memory) comes with the drift view.
6. **Cross-venue groups.** Today group commands go to the paper core only, so a group holds
   paper accounts. The copier's main use is one leader account at one venue and followers at
   others (prop firms on different brokers). That needs:
   - group commands dispatched per member to that member's core: `Trading::submit` splits a
     group command by venue;
   - `VenueIds` translating `Event::GroupCommand`'s member command and order ids;
   - a group's saved members that aren't listed yet (a venue connecting later) kept through
     `SetGroupMembers`.

   The per-venue split is the main work; each venue core already checks its own accounts'
   rules.
7. **Safety.** Copying to a live account is live order routing (owner only, decision 0023).
   The copier ships paper → paper first, then Sim followers, then live behind the same owner
   gate. Flatten and Cancel all on a copy group stay ungated, as they are for every group now.

## Open questions for the owner (when roadmap 14 starts)

- Does a follower copy the leader's working orders (limits rest at every follower) or only
  fills (followers get market orders after the leader fills: simpler, but they get worse
  prices)?
- What should "Match leader" do with a follower whose rules refuse the gap order: show the
  refusal, or offer a smaller size that fits?

---

# Implementation blueprint (drafted 2026-12-14, against `origin/main` 30acbcf0)

Status: a plan only. Everything above stays the design; this part says where each piece goes
in today's code, in what order, and what each test proves. Choices marked **Decided
(proposal)** are the planning default. The owner can redirect them, and the open questions
above still stand. Venues named here (ProjectX/TopstepX, Tradovate) depend on proposed
decisions 0041 and 0042. Rithmic and Sierra DTC follow 0014 and 0023.

## B0. What the code does today

- `Trading::submit` (`crates/lines-app/src/trading.rs`) routes a command by its note
  (`note_for`). Group commands have no note, so **every group command goes to the paper core**
  (`self.handle`). A group can therefore act on paper accounts only (`docs/known-gaps.md`).
- Each venue (Sierra DTC today; Rithmic, TopstepX and Tradovate later) has its own core behind
  its own handle in `Trading::venues`, with `VenueIds` translating its command and order ids
  into the shared cache's id space (tag in the top 16 bits). `VenueIds` handles
  `Event::Order` and `Event::Fill` but not `Event::GroupCommand`.
- The paper core owns the groups (`core/groups.rs`, saved in the trading file).
  `set_group_members` accepts only accounts that core knows, so a venue account can't be a
  member.
- `AccountGroup::sizing` (`MemberSize { num, den }`, exact, refuses non-whole sizes) exists,
  but no command or UI sets it.
- `group_command_of` (the order → group command map) is kept in memory and capped at 4096,
  pruned to held orders.

## B1. Per-venue split of group commands

**Decided (proposal):** groups stay owned by the paper core (the "home" core, so the trading
file stays the one place they're saved). The app splits each group command by venue and sends
each core only its own members, with the origin attached.

1. **New core command** (`lines-trading/src/command.rs`):

   ```rust
   /// A group order's part for this core's own members (sent by the app's split, never by
   /// a pane). Each member's order is fully resolved by the sender: its own contract and
   /// quantity. Its orders map to `origin` in `group_command_of`.
   GroupPlaceMembers {
       origin: CommandId,          // the app's id for the whole group command
       group: String,              // for messages and the origin journal only
       order: GroupOrder,          // the leader's (or pane's) order: kind, side, prices, brackets
       members: Vec<MemberOrder>,  // this core's accounts only, in group order
   },

   pub struct MemberOrder {
       account: AccountId,
       contract: ContractKey,      // after the follower's ContractMap (NQ -> MNQ)
       qty: Qty,                   // B3's copy_qty, already whole and > 0
   }
   ```

   - Sizing and mapping are done **before** the command, by the app's split (pane group
     orders) or by the copier (B4), with B3's `copy_qty`. The core never re-sizes.
   - The core builds each member's command with `GroupOrder::for_member`, substituting the
     member's `contract` and `qty`.
   - **Prices with a mapped contract:** NQ and MNQ share a price grid, so prices carry over
     unchanged. A mapping between products whose price scale or tick differs is refused when
     the `ContractMap` is saved.
   - The per-member checks are the same code as `GroupPlace` (factor out the closure). A member this core doesn't hold is refused for that member alone ("not on
   this venue"). Strategies may not send it (the same refusal `GroupPlace` gives).
   `GroupCancelAll` and `GroupFlatten` get `GroupCancelMembers` and `GroupFlattenMembers`
   twins the same way: never gated, as now.
2. **App split** (`trading.rs`, a new `fn submit_group(&self, …)` called from `submit` before
   `note_for`):
   1. Resolve the group's members and sizes from the cache's group list (published by the home
      core).
   2. Check the pane's `members` snapshot the way `GroupPlace` does now: refuse the whole
      command if the members changed.
   3. Take an **origin id** from the **same** `local_ids` counter the read-only denials use
      (`u64::MAX - n`, `trading.rs`), never a second counter, so a denial and a group command
      can never share an id in the shared cache.
   4. Partition the members by `AccountInfo::venue` (`None` = paper).
   5. Send each part as `GroupPlaceMembers` through that venue's `ids.to_local`.
   6. Record `origin → [(venue, local command id)]` in a `GroupFanout` table.
   7. A member that is read-only, or not listed now (`NOT_LISTED`), is refused in the app
      with that reason, with no round trip.
3. **Merging answers:** each core answers its part with an `Event::GroupCommand`. The pump
   translates it with **`VenueIds::group_to_global`** (new: each `MemberResult.command`
   through `venue_command(tag, …)` and each order id through `ids.order(…)`), then gives it
   to `GroupFanout`. Once every part has answered, `GroupFanout` emits **one** merged
   `Event::GroupCommand { id: origin, group, results }`, in the group's member order, followed
   by the group command's own `Event::Command { id: origin, … }`, as `group_each` does today.
   - Each part's own `Event::Command` (its local id) is consumed by `GroupFanout` and never
     reaches panes.
   - The merged `Event::Command` carries the union of every member's order ids.
   - It is `Err` when every member in every part was refused, so a group order never reads as
     placed when nothing was (`core/groups.rs`).
   - **Unknown needs a type:** `MemberResult.result` and `Event::Command`'s result are
     `Result<Vec<OrderId>, Reject>` today and can't say "unknown". Add
     `MemberResult::pending: bool` (serde default `false`, so no migration) and an
     `Event::GroupCommand` field `incomplete: bool`. A pending member's `result` is
     `Ok(vec![])`, and readers must check `pending` first; it never maps to `Err`.
   - A part that doesn't answer within 5 s (a venue thread stalled or disconnected; timed on
     the passed clock, so tests use a manual clock, never sleeps) gets a per-member
     **unknown** result ("no answer from the venue yet"). It is never dropped silently, and
     it **never counts as refused**: with any unknown member, the merged `Event::Command` is
     an unknown outcome, not `Err`. The venue may have placed the order.
   - A late answer still updates the orders it names, and the group row then shows it.
4. **Paper-only groups keep today's path**, so nothing changes for them. The split runs
   whenever any member is **not a home-core account**: a listed venue account, or a member B2
   kept whose venue isn't connected. Such a member gets `NOT_LISTED` from the app, never
   `UnknownAccount` from the home core. That avoids churn in existing tests.

**Tests:** a fake venue core (the existing test broker) plus paper. One group with paper, Sim
and venue members, where one venue member is refused by its prop rule: one merged event, ids
translated, the refusal named, the others placed. A stalled venue part gets a timed-out member
result. A changed member list refuses everything.

## B2. Members not listed yet

`SetGroupMembers` and `CreateGroup` both take known accounts only today (the same
`group_members` check in `core/groups.rs`). Change that one check in the **home core**, so a
group can be created with venue members directly:

- the app tells it which foreign accounts exist (`TradingCore::set_foreign_accounts`, called
  by the venue watcher whenever `ACCOUNTS_EPOCH` moves);
- `set_group_members` accepts an account that the home core knows, that is foreign and listed,
  or that **was already a member of this group** (kept through a venue that hasn't connected
  this run);
- a brand-new unknown id is refused as now.

Members kept this way show in Settings › Groups as "<label> · not connected" (dimmed, with
the reason). Group orders refuse them per member with `NOT_LISTED`. This is a saved-format
change only if the group file shape changes. It doesn't: members stay `Vec<AccountId>`, so no
migration is needed.

## B3. Exact sizing with contract mapping

A follower's quantity, from the leader's quantity `q` in product `L`, mapped to the follower's
product `F`:

```
follower_qty = q × num × micro(L) / (den × micro(F))
```

- `micro(P)` is `P.micro.per_contract` when `P` has a micro relation, and **1 when `P` is that
  micro**.
- Mapping is allowed only when `L` and `F` are the same product, or share one micro product
  (NQ ↔ MNQ, ES ↔ MES). Otherwise the follower is refused: "no mapping from ZB to …".
  `Product::micro_units`' fallback (10 for any full-size future) is **not** used for mapping:
  it is a prop-cap estimate, not an equivalence.
- The result is computed in `i128` and must be a whole number above zero. Otherwise the
  follower is refused with the exact fraction ("1 × 1/3 NQ → 10/3 MNQ is not whole"). Never
  rounded (0002).
- Examples:
  - NQ 1 at 1:1 → MNQ 10;
  - ES 2 at 1:2 → MES 10;
  - MNQ 5 → NQ at 1:1 → refused (5/10);
  - MNQ 10 → NQ at 1:1 → NQ 1.

The code is a pure function in `lines-trading/src/group.rs`:
`fn copy_qty(q: Qty, size: MemberSize, from: &Product, to: &Product) -> Result<Qty, Reject>`,
with property tests (integer results only; mapping there and back at 1:1 is the identity when
it is whole). `ContractMap` (saved per follower: leader product → follower product) is an
optional field on `AccountGroup`, so no migration is needed. The contract (month) follows the
follower product's front month from the resolver, and alignment (0024, generalized in
proposed 0042) applies per follower.

## B4. Leader, copy engine and its gate

- `AccountGroup` gains optional fields:
  - `leader: Option<AccountId>`;
  - `copy: Option<CopyMode>` (`Fills` | `WorkingOrders`);
  - `maps: BTreeMap<AccountId, ContractMap>`;
  - `throttle: BTreeMap<AccountId, FollowerPolicy>` (B6, B7).

  All have serde defaults, so this is not a version bump. A group with a leader is a
  **copy group**.
- **Engine:** `lines-trading/src/copier.rs`, a pure state machine (events in, commands out,
  clock passed in), testable on replays (like strategies, 0025). It runs on its own thread in
  `trading.rs`, fed by the merged event stream (all venues, shared ids), and never on the UI
  thread (0012).
  - **Fills mode (Decided (proposal) as the first mode, for cross-venue):** on each leader
    fill (`Event::Fill` on the leader), the copier sizes from the **cumulative** position,
    not from the fill alone:
    1. `target = map_position(leader position after the fill)` (B5).
    2. `owed = target − (follower position + follower copy orders still working)`.
    3. If `owed` is whole and non-zero, it sends one `GroupPlaceMembers` market order for
       it, through B1's split, with `origin` = a new copy-origin id. A part that isn't whole
       yet waits for the next fill.

    Example: the leader's NQ 2 at 1:2 filling as 1 + 1 gives the follower 0 after the first
    fill (1/2 isn't whole) and 1 after the second. A fill-by-fill copy would refuse both.
  - **Working-orders mode:** leader `Place`, `Modify` and `Cancel` are mirrored. Built after
    Fills, paper → paper first.
- **Source:** `Source::Copier(CopyGroupId)`, a new `Source` variant (`Source` is `Copy`, so it
  carries a small id the copier assigns to each copy group, not the group's name). It is
  automated, so it is held to a **copier gate** in the core, like `strategy_gate.rs` and
  `agent_gate.rs`:
  - paper followers are always allowed;
  - venue followers need the owner's switch, and only on accounts that venue's own stage
    admits (for TopstepX, class Practice only, never just `Simulated`: decision 0041 §6);
  - live followers need the live gate (0023) and a per-follower "copy to live" confirmation.

  Only the owner enables live copying. A **person's** Flatten and Cancel all on a copy group
  (`Source::Dom`, `Chart`, `Hotkey` or `Palette`) stay ungated, as for every group now. The
  copier's own flatten (B6's `PauseAndFlatten`) is `Source::Copier` and is held to this gate.

## B5. Origin journal, drift and "Match leader"

- **Origin journal:** an append-only file `copier/origins.jsonl` beside the trading file, in the
  trade journal's pattern (`docs/invariants.md`, trade journal):
  - a header line `{"copier_origins":1}`;
  - a torn last line is dropped on read and cut before appending;
  - a newer version is left alone and not written;
  - pruning rewrites the kept records to a temporary file beside it and renames it in.

  It is a new saved format (tier B). A migration test comes with its first version bump, not
  before. One record per follower action:

  ```json
  {"origin":…,"at":…,"group":"…","leader_event":{"account":…,"fill":…|"order":…},
   "follower":…,"command":…,"orders":[…],"result":"placed"|"refused"|"rejected"|"partial"|"unknown","reason":"…"}
  ```

  `group_command_of` keeps answering from memory. After a restart the journal answers for
  orders the core no longer holds. Records are pruned after 30 trade dates. Account ids stay
  in the user's own data directory and are never logged.
- **Drift** (pure, `copier::drift`): for each follower and contract,
  `expected = map_position(leader_position, …)` and `drift = expected − follower_position`.
  - `map_position` is B3's formula without the "above zero" condition: signed, and 0 for a flat
    leader. That makes "leader flat, follower long" a drift that Match leader closes.
  - `copy_qty` (orders) keeps requiring a whole number above zero.
  - Unknown (not zero) when the leader's or the follower's venue isn't connected, or its
    positions aren't known yet.
  - A leader position that doesn't map to a whole number reads "can't mirror exactly", never
    a rounded drift.
  - Shown on the group's row in the groups view (`groups_view.rs`), for example "Eval 2: flat,
    leader long 2 (copy refused: daily loss)", using the origin journal for the cause.
- **"Match leader":** one press sends the follower a market order for `drift` (the reducing
  side first if the sign flips: close, then open). It goes through B1 with
  `Source::Copier`, so every per-follower check applies. A refusal shows the refusal.
  **Decided (proposal):** never offer a smaller size automatically; the trader can set a
  smaller ratio. Disabled with the reason when drift is unknown or zero.

## B6. Consistency-ceiling auto-throttle (per follower)

Purpose: no copied runner trade pushes a follower's day past its firm's consistency limit
(the best day's share of profit).

- **Policy** (`FollowerPolicy::consistency_ceiling: Option<Ceiling>`):
  - `pct`: whole percent, below the firm's rule, for example 28 for a 30 % rule;
  - `of`: `ProfitTarget` or `TotalProfit`;
  - `on_reach`: `Pause` | `PauseAndFlatten`.
- **Today's figure** `D` = the follower's realized + open P&L for the current trade date, fees
  included.
  - `RuleTracker` computes this for the daily loss, but `RuleStatus` doesn't expose it, and
    `daily_loss_left` is `None` without a daily loss limit.
  - So this adds an optional `RuleStatus::today: Option<Money>` (always filled when a preset
    applies), computed once in `RuleTracker`, not again in the copier.
- **Base** `B`:
  - `ProfitTarget`: the preset's `profit_target`. Conservative, because a payout needs total
    ≥ target.
  - `TotalProfit`: `max(profit_target, balance + open P&L − start balance)`. That total already
    includes today, so `D` is not added again.
  - No `profit_target` in the preset: the policy can't be switched on for that follower, and
    Settings says why.
- **Trigger**, exact in `Money` (i128): `D × 100 ≥ pct × B`. The preset's `profit_target` is
  whole currency units (`i64`), so `B` is `Money::whole(profit_target)` before comparing. Then:
  - `Pause`: the follower stops receiving new **entries** for the rest of the trade date. Exits
    and bracket legs of copies already open still follow the leader, so a pause never strands
    a position. The row reads "Paused: consistency ceiling (28 % of target today)".
  - `PauseAndFlatten`: also flattens that follower, as `Source::Copier` (not `Source::Rule`,
    which no automation gate holds). Off by default. It is an order the trader didn't place, so on a
    venue account it requires the copier gate's live or Sim permission.
- **Warning band:** at `pct − 3`, the row shows the figure in warning style, with a glyph and
  text (not color alone).
- **Reverse state:** the pause ends at the next trade date. "Resume copying" lifts it early
  after a confirm that states today's figure. Turning the policy off removes it.
- **Tests:** a manual clock and synthetic fills: under, at and over the ceiling; a runner whose
  open P&L crosses it (the pause comes on the mark, not only on a fill); exits still copied
  while paused; reset at the next trade date; exact boundaries (D × 100 = pct × B triggers).

## B7. Drawdown-buffer dynamic sizing (per follower)

Purpose: shrink a follower's copies as its trailing-drawdown cushion narrows, without ever
inventing a fractional contract.

- **Cushion** `C` = `RuleStatus::to_drawdown` (equity − threshold), as a share of the preset's
  `TrailingDrawdown::amount` `A`.
- **Policy** (`FollowerPolicy::buffer_tiers: Vec<Tier>`): tiers ordered by
  `min_cushion_pct`, each with a `factor: MemberSize`. Default when switched on:
  - ≥ 75 % → 1/1;
  - ≥ 50 % → 1/2;
  - ≥ 25 % → 1/4;
  - below → pause entries.
- **Effective size** = base `MemberSize` × tier factor (rational multiply, reduced by gcd),
  then B3. A non-whole result refuses that copy with both fractions named. It never floors.
  A trader who wants copies at small cushions sets ratios that stay whole (for example, map
  NQ → MNQ).
- **Hysteresis:** the tier steps **down** at once (on any mark) and steps **up** only at the
  next trade date, so a bounce doesn't resize mid-session. The tier is evaluated when a copy
  is made. Open copies are **never** trimmed by a tier change; Match leader uses the current
  tier.
- **Exact arithmetic:** `C × 100 ≥ min_pct × A` in `Money` (i128), with
  `A = Money::whole(TrailingDrawdown::amount)` (that amount is whole currency units, `i64`).
- **Tests:** each boundary, a step down while a position is open (no trim), step up only at
  the date change, an end-of-day drawdown mode (the threshold moves at the close only), and a
  locked threshold (the threshold stops trailing up; the cushion still shrinks as equity
  falls).

## B8. UI (needs an HTML mock shown to the owner first)

- **Settings › Groups:** "Leader" choice, "Copy" (Fills or Working orders), and per follower:
  the ratio ("Copy ratio" column from the approved groups mock), product map, consistency
  ceiling, buffer tiers. Keys and palette entries: "Pause copying", "Resume copying" and
  "Match leader" go through `commands::BINDINGS` with no default letter keys.
- **Group row:** each follower's state (copying, paused with reason, not connected), drift,
  and the last copy result. Narrow widths drop the cause text before the state word.
- **Account chip** on a follower pane: a "COPY" badge beside PAPER, SIM or LIVE, so a trader
  never mistakes a follower pane for a manual one.
- **Screenshots** in dark and light, standard and colorblind palettes. The gallery gains a
  copy group with one paused and one drifting follower.

## B9. Order of work (each a PR, tier noted)

1. B3 `copy_qty` and `ContractMap`. Pure, tier B (saved field).
2. B1 split, `GroupPlaceMembers`, `VenueIds::group_to_global`, `GroupFanout`. Tier B.
3. B2 members not listed yet. Tier B.
4. B5 origin journal (versioned) and drift, read-only in the groups view. Tier B.
5. B4 copier engine, Fills mode, paper → paper, `Source::Copier`, copier gate. Tier B.
6. B6 and B7 policies. Tier B.
7. B8 UI from the approved mock. Tier A/B with screenshots.
8. Sim followers (Sierra Sim, TopstepX Practice per 0041, Tradovate demo per 0042), each after
   the owner's go. Live followers only when the owner enables them.

`ROADMAP.md` row 14 and `docs/known-gaps.md` (the paper-only groups and unsaved origin map
lines) are updated in the PRs that close them.
