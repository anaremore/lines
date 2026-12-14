# 0042: Tradovate through vendor partnership, with execution-only use on another data source

**Status:** Proposed (drafted 2026-12-14 for the owner; not accepted, nothing built). If it is
accepted, it reverses the ROADMAP row "Not planned: Tradovate".

**Context:**
- Many prop firms clear futures accounts through Tradovate (NinjaTrader Group). Lines can't
  reach those accounts today.
- **Commercial terms, as reported to the planning thread (all to confirm; money and terms are
  owner only):**
  - A trader's **personal API access** is an add-on subscription (reported at about $25 a
    month) that requires a funded live retail account (reported minimum about $1,000).
  - It **isn't available on prop-firm accounts**: those log in through the firm's own
    arrangement, not the trader's retail entitlement.
  - **Streaming market data** from Tradovate's WebSocket to a third-party app makes that app a
    CME sub-vendor under an Information License Agreement (reported at roughly $290–$500 or
    more a month, plus per-user exchange fees).
- **Vendor partners** (NinjaTrader Group's OAuth partner program) let a trader sign in with
  their own Tradovate or prop-firm login through OAuth. The partner holds an app id and secret
  (`cid` and `sec`). As reported, that lets prop-firm accounts connect, and the trader pays no
  API add-on.
- Decision 0018 already lets an account trade on a data source other than its broker's own,
  behind an explicit override with a persistent warning badge. That badge isn't built
  (`docs/known-gaps.md`). Decision 0024 defined contract alignment for the first live broker.

**Decision (proposed):**

1. **Stage A: apply for the vendor partnership (owner action).** The owner applies to
   NinjaTrader Group's OAuth vendor partner program. The partner credentials (`cid`, `sec`)
   are never in the public repo, a log, a recording or a screenshot (0010, 0014, 0020).
   - A secret shipped inside any distributed binary can be extracted, official builds
     included, so Lines doesn't pretend otherwise.
   - **Preferred:** a public-client OAuth flow (authorization code with PKCE, no `sec` in the
     app), if the vendor offers one.
   - **Otherwise:** the owner decides, with the vendor, whether a `sec` embedded in the
     official build (from the private repo's build secrets) is acceptable under the partner
     terms, knowing it is extractable. That is a tier C call.
2. **Stage B: execution only, in parallel.** A private `tradovate` `BrokerExtension` (orders,
   accounts, positions, fills) **with no Tradovate market data**. Its accounts trade on a
   separate data source the trader already has (Databento, Rithmic, or another connector).
   - As reported (T2 in the brief, to confirm), this avoids the sub-vendor data license,
     because Lines never shows Tradovate's prices.
   - It works first on the trader's personal API access (a retail account), and on prop
     accounts once Stage A grants OAuth.
3. **Finish decision 0018's cross-source rule for every broker, publicly:**
   - **Persistent warning badge:** a broker account trading on a pane whose source isn't that
     broker's own shows a badge in the pane header and the account chip ("prices from
     <source>"). It is not dismissible while the pairing lasts, and never shown by color alone.
   - **Contract alignment generalized from 0024:** an order is allowed only when the pane's
     contract, Lines' front-month resolver (unless pinned), and the broker's own contract
     definition agree exactly on product, year and month, and on price scale. A mismatch
     blocks with the reason in the header.
   - **Price sanity:** a limit or stop more than a configurable number of ticks from the
     broker's last reported fill or order price shows a confirm step (the data source may lag
     or lead the venue). Off by default for paper.

   This part is public: it is generic, and names no vendor.
4. **Protocol (private connector; see `docs/briefs/tradovate.md`):**
   - Tradovate's WebSocket API (SockJS-style frames `o`, `h`, `a[…]`, `c[…]`);
     newline-separated requests (`endpoint\nid\nquery\nbody`); a client heartbeat `[]` every
     2.5 s.
   - Its penalty-ticket rate limiter (`p-ticket`, `p-time`, `p-captcha`) is obeyed exactly.
   - `user/syncrequest` gives the atomic startup snapshot.
   - `orderStrategy/startOrderStrategy` and `modifyOrderStrategy` give server-held brackets.
     With them the broker may declare `BrokerCaps { oco: true, server_brackets: true, .. }`
     once a Sim test proves the semantics.
5. **The safety stages from 0023 apply, with 0041's account class rule:** observe; then the
   venue's demo environment; then live accounts behind the owner's live gate.
   - An account is `Simulated` only when it is in the demo environment **and** isn't a
     prop-firm account (no prop or OAuth-firm marker).
   - A prop evaluation or funded account is `Live`, wherever the venue hosts it. A prop
     evaluation run on the venue's demo servers shows LIVE and gets the live gate, never
     stage 2.
   - Anything the venue doesn't describe is `Unknown`.

**Alternatives considered:**
- **Personal API keys with Tradovate market data.** Rejected: it doesn't reach prop accounts
  (the main use), and, as reported (T2), showing the streamed data would make Lines a
  sub-vendor (a monthly license cost, with reporting duties).
- **Wait for the partnership before building anything.** Rejected: the execution-only
  broker, the cross-source badge and alignment are needed anyway (Rithmic data with a
  different broker, the copier in roadmap 14). Building them first loses nothing if
  partnership is granted.
- **Screen-scrape or automate Tradovate's web trader.** Rejected: against its terms, and
  unsafe.

**Consequences:**
- Owner actions: the partner application and its terms (tier C), any license or fee, and the
  first Sim and live orders.
- The public cross-source badge, generalized alignment and price sanity become a roadmap 12
  item. They also serve ProjectX (0041) when a trader pairs it with another source, and the
  copier.
- `docs/known-gaps.md` keeps its line on the missing 0018 badge until the public part ships.
- The engineering plan is in `docs/briefs/tradovate.md`.
