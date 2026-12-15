//! Cross-source execution safety (decisions 0018, 0024 and 0042 §3): a broker account trading
//! on a pane whose prices come from another source than the broker's own. Pure: the rules the
//! panes and `Trading::submit` ask, with no UI.
//!
//! - **The badge** ([`prices_from`]): a venue account (never paper) on a pane whose source isn't
//!   its broker's [`data_source`](lines_trading::extension::BrokerExtension::data_source) shows
//!   "⚠ prices from <source>" for as long as the pairing lasts. It can't be dismissed.
//! - **Contract alignment** ([`check_contract`], [`front_drift`]): a new order on a venue account
//!   needs the venue's own definition of the contract, when it reported one, to agree on the
//!   product, the delivery (year and month) and the price scale, and a pane following a product
//!   to be on Lines' front month. A mismatch blocks entries with the reason; Flatten and Cancel
//!   all never come through here.
//! - **Price sanity** ([`SanityArm`]): on a cross-source venue pane, a limit or stop (or a drag)
//!   more than the setting's ticks from the broker's last fill or working order price waits for
//!   a second press of the same order (CONFIRM), never a dialog.

use std::time::{Duration, Instant};

use lines_core::{CivilDate, ContractKey, Delivery, Price, PriceScale, Product};
use lines_trading::OrderId;
use lines_trading::extension::VenueContract;

/// The venue defines the contract as another product.
pub const PRODUCT_DIFFERS: &str = "misaligned: broker's product differs";
/// The venue's contract has another year or month.
pub const MONTH_DIFFERS: &str = "misaligned: broker's contract month differs";
/// The venue prices the contract on another scale.
pub const SCALE_DIFFERS: &str = "misaligned: broker's price scale differs";
/// The pane follows its product, but shows a contract that isn't Lines' front month.
pub const NOT_FRONT: &str = "misaligned: not the front month";

/// Price sanity's default: a limit or stop this many ticks from the broker's last price asks
/// for a second press (Settings › Order entry; 0 is off).
pub const DEFAULT_MAX_TICKS: u32 = 40;
/// The largest value the setting takes.
pub const MAX_TICKS_LIMIT: u32 = 500;
/// How long a price-sanity question waits for its second press: exactly as long as its CONFIRM
/// flash shows, so the words never go while the second press would still send.
pub const CONFIRM: Duration = crate::trading::FLASH;

/// The pane's source, when a venue account on it trades on prices from another source than
/// its broker's own: `paper` accounts never; a broker with no market data of its own (`None`)
/// always.
pub fn prices_from<'a>(
    paper: bool,
    venue: bool,
    broker_source: Option<&str>,
    pane_source: &'a str,
) -> Option<&'a str> {
    if paper || !venue || broker_source.is_some_and(|b| b.eq_ignore_ascii_case(pane_source)) {
        None
    } else {
        Some(pane_source)
    }
}

/// The badge's words: "⚠ prices from Replay"; `narrow`: "⚠ Replay" (the tooltip says the
/// rest). The glyph and the words carry it, never the color alone.
pub fn badge_text(source_label: &str, narrow: bool) -> String {
    if narrow {
        format!("⚠ {source_label}")
    } else {
        format!("⚠ prices from {source_label}")
    }
}

/// The badge's tooltip.
pub fn badge_tip(source_label: &str) -> String {
    format!(
        "Prices from {source_label}, not this broker's own market data: the broker may fill at \
         other prices"
    )
}

/// Whether the venue's own definition of `contract` (if it reported one) agrees with the
/// pane's: the product (`symbol`), the delivery and the price `scale`. No definition for it:
/// nothing reported yet, so nothing to disagree with.
pub fn check_contract(
    defs: &[VenueContract],
    contract: ContractKey,
    symbol: &str,
    scale: PriceScale,
) -> Result<(), &'static str> {
    let Some(def) = defs.iter().find(|d| d.routes == contract) else {
        return Ok(());
    };
    if !def.symbol.eq_ignore_ascii_case(symbol) {
        Err(PRODUCT_DIFFERS)
    } else if def.delivery != contract.delivery {
        Err(MONTH_DIFFERS)
    } else if def.price_scale != scale {
        Err(SCALE_DIFFERS)
    } else {
        Ok(())
    }
}

/// A pane following its product (`follows`) must be on Lines' front month for `today`
/// (decision 0013's resolver, never stepping back from `contract`). A pane pinned to a
/// contract isn't checked (decision 0024: the pin is the trader's explicit choice).
pub fn front_drift(
    product: &Product,
    follows: bool,
    contract: ContractKey,
    today: CivilDate,
) -> Result<(), &'static str> {
    if !follows || !matches!(contract.delivery, Delivery::Monthly { .. }) {
        return Ok(());
    }
    match lines_core::roll::resolve_front(product, today, Some(contract), None, &[]) {
        Some(f) if f.contract != contract => Err(NOT_FRONT),
        _ => Ok(()),
    }
}

/// How many whole ticks `price` is from `reference` (`tick`: price units per tick; none is
/// measured without a tick). Exact for any two prices: never overflows.
pub fn ticks_away(price: Price, reference: Price, tick: i64) -> u64 {
    if tick <= 0 {
        return 0;
    }
    price.0.abs_diff(reference.0) / tick.unsigned_abs()
}

/// The broker's last price for an account's contract: its newest fill there, else its newest
/// working order with a price there (`orders`: those the broker acknowledged). `None`: the
/// broker hasn't spoken of it this session, and there is nothing to compare with.
pub fn reference_price(
    newest_fill: Option<Price>,
    orders: impl Iterator<Item = (OrderId, Option<Price>)>,
) -> Option<Price> {
    newest_fill.or_else(|| {
        orders
            .filter_map(|(id, p)| p.map(|p| (id, p)))
            .max_by_key(|(id, _)| *id)
            .map(|(_, p)| p)
    })
}

/// The CONFIRM line for an order `ticks` from the broker's last price.
pub fn sanity_message(ticks: u64, drag: bool) -> String {
    let again = if drag { "drag again" } else { "press again" };
    format!("price is {ticks} ticks from the broker's last price: {again} to send")
}

/// The order waiting for its second press: the whole command (`K`), so only the very same
/// order (account, contract, side, kind, size, price, bracket; a drag's order and size) sends
/// on the second press, never another one at that price.
#[derive(Debug)]
pub struct SanityArm<K = lines_trading::Command>(Option<(K, Instant)>);

impl<K> Default for SanityArm<K> {
    fn default() -> Self {
        SanityArm(None)
    }
}

impl<K: PartialEq> SanityArm<K> {
    /// A press of `key` at `now`: `true` if it is the second press of the order waiting (sent;
    /// the wait ends), `false` if it is a first press (it waits now, replacing any other).
    pub fn press(&mut self, key: K, now: Instant) -> bool {
        if let Some((k, at)) = self.0.take()
            && k == key
            && now.saturating_duration_since(at) <= CONFIRM
        {
            return true;
        }
        self.0 = Some((key, now));
        false
    }

    /// No order waits any more (Esc, or another command sent).
    pub fn clear(&mut self) {
        self.0 = None;
    }

    /// Whether an order waits for its second press (tests).
    #[cfg(test)]
    pub fn waiting(&self) -> bool {
        self.0.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lines_core::Month;
    use lines_trading::AccountId;

    fn es() -> Product {
        lines_feed::catalog::by_symbol("ES").unwrap()
    }

    fn def(
        routes: ContractKey,
        symbol: &str,
        delivery: Delivery,
        scale: PriceScale,
    ) -> VenueContract {
        VenueContract {
            routes,
            symbol: symbol.into(),
            delivery,
            price_scale: scale,
        }
    }

    #[test]
    fn the_badge_shows_only_for_a_venue_account_on_another_source() {
        // Paper: never, whatever the source.
        assert_eq!(prices_from(true, false, None, "replay"), None);
        // A venue account on its broker's own source: none.
        assert_eq!(prices_from(false, true, Some("feedco"), "feedco"), None);
        // An execution-only broker (no data of its own): always.
        assert_eq!(prices_from(false, true, None, "feedco"), Some("feedco"));
        // A broker with its own data, on a pane of another source.
        assert_eq!(
            prices_from(false, true, Some("feedco"), "replay"),
            Some("replay")
        );
        // Not a venue account (a waiting or unknown one is never "paper" here, but has no
        // broker to compare with).
        assert_eq!(prices_from(false, false, None, "replay"), None);
        // The same source however it is spelled: no badge.
        assert_eq!(prices_from(false, true, Some("FeedCo"), "feedco"), None);
        assert_eq!(badge_text("Replay", false), "⚠ prices from Replay");
        assert_eq!(badge_text("Replay", true), "⚠ Replay");
        assert!(badge_tip("Replay").starts_with("Prices from Replay"));
    }

    #[test]
    fn alignment_needs_the_venues_definition_to_agree() {
        let p = es();
        let z26 = ContractKey::monthly(p.id, 2026, Month::new(12).unwrap());
        let h27 = ContractKey::monthly(p.id, 2027, Month::new(3).unwrap());
        let scale = p.price.scale;
        // Nothing reported: not held.
        assert_eq!(check_contract(&[], z26, "ES", scale), Ok(()));
        // Reported for another contract only: nothing about this one.
        let other = [def(h27, "ES", h27.delivery, scale)];
        assert_eq!(check_contract(&other, z26, "ES", scale), Ok(()));
        // Agrees exactly.
        let same = [def(z26, "ES", z26.delivery, scale)];
        assert_eq!(check_contract(&same, z26, "ES", scale), Ok(()));
        // Product, month, year, scale: each blocks with its reason.
        let product = [def(z26, "NQ", z26.delivery, scale)];
        assert_eq!(
            check_contract(&product, z26, "ES", scale),
            Err(PRODUCT_DIFFERS)
        );
        let month = [def(z26, "ES", h27.delivery, scale)];
        assert_eq!(check_contract(&month, z26, "ES", scale), Err(MONTH_DIFFERS));
        let year = [def(
            z26,
            "ES",
            Delivery::Monthly {
                year: 2027,
                month: Month::new(12).unwrap(),
            },
            scale,
        )];
        assert_eq!(check_contract(&year, z26, "ES", scale), Err(MONTH_DIFFERS));
        let other_scale = PriceScale::new(1, 1000);
        assert_ne!(other_scale, scale);
        let scaled = [def(z26, "ES", z26.delivery, other_scale)];
        assert_eq!(
            check_contract(&scaled, z26, "ES", scale),
            Err(SCALE_DIFFERS)
        );
    }

    #[test]
    fn a_pane_following_its_product_must_be_on_the_front_month() {
        let p = es();
        let today = CivilDate::new(2026, 11, 5).unwrap();
        let front = lines_core::roll::resolve_front(&p, today, None, None, &[])
            .unwrap()
            .contract;
        assert_eq!(front_drift(&p, true, front, today), Ok(()));
        // An expired-side contract while following: drift, blocked.
        let summer = CivilDate::new(2026, 8, 1).unwrap();
        let before = lines_core::roll::resolve_front(&p, summer, None, None, &[])
            .unwrap()
            .contract;
        assert!(before < front);
        assert_eq!(front_drift(&p, true, before, today), Err(NOT_FRONT));
        // Pinned: the trader's explicit choice, never blocked here.
        assert_eq!(front_drift(&p, false, before, today), Ok(()));
        // A later contract while following (volume rolled early): never stepped back.
        let next = lines_core::roll::next_contract(&p, front).unwrap();
        assert_eq!(front_drift(&p, true, next, today), Ok(()));
    }

    #[test]
    fn price_sanity_measures_from_the_brokers_last_price() {
        let tick = 25;
        assert_eq!(ticks_away(Price(600_000), Price(599_000), tick), 40);
        assert_eq!(ticks_away(Price(599_000), Price(600_000), tick), 40);
        assert_eq!(ticks_away(Price(600_010), Price(600_000), tick), 0);
        // Extreme prices never overflow (nor wrap below the setting); no tick measures none.
        assert_eq!(
            ticks_away(Price(i64::MAX), Price(i64::MIN), 1),
            u64::MAX,
            "the whole range"
        );
        assert_eq!(
            ticks_away(Price(i64::MIN), Price(i64::MAX), 25),
            u64::MAX / 25
        );
        assert_eq!(
            ticks_away(Price(i64::MIN), Price(0), tick),
            (1u64 << 63) / 25
        );
        assert_eq!(ticks_away(Price(i64::MAX), Price(0), 0), 0);
        assert_eq!(ticks_away(Price(i64::MAX), Price(0), -25), 0);
        // The newest fill wins; else the newest working order with a price.
        let orders = [
            (OrderId(3), Some(Price(10))),
            (OrderId(7), None),
            (OrderId(5), Some(Price(20))),
        ];
        assert_eq!(
            reference_price(Some(Price(1)), orders.iter().copied()),
            Some(Price(1))
        );
        assert_eq!(
            reference_price(None, orders.iter().copied()),
            Some(Price(20))
        );
        assert_eq!(reference_price(None, std::iter::empty()), None);
        assert_eq!(
            sanity_message(52, false),
            "price is 52 ticks from the broker's last price: press again to send"
        );
        assert!(sanity_message(52, true).contains("drag again"));
    }

    #[test]
    fn a_held_order_sends_on_its_second_press_only() {
        let limit = |side, price| {
            lines_trading::Command::PlaceOrder(lines_trading::OrderSpec {
                account: AccountId::new("v"),
                contract: ContractKey::monthly(
                    lines_feed::catalog::ES,
                    2026,
                    Month::new(12).unwrap(),
                ),
                side,
                qty: lines_core::Qty(1),
                kind: lines_trading::OrderKind::Limit {
                    price: Price(price),
                },
            })
        };
        let key = |price| limit(lines_trading::Side::Buy, price);
        let t0 = Instant::now();
        let mut arm = SanityArm::default();
        // The other side at the same price is another order: it waits too.
        assert!(!arm.press(key(1), t0));
        assert!(!arm.press(limit(lines_trading::Side::Sell, 1), t0));
        let mut arm = SanityArm::default();
        assert!(!arm.press(key(1), t0), "first press waits");
        assert!(
            arm.press(key(1), t0 + Duration::from_secs(1)),
            "second sends"
        );
        assert!(
            !arm.press(key(1), t0 + Duration::from_secs(2)),
            "then waits again"
        );
        // Another price is another order: it waits, and replaces the first.
        assert!(!arm.press(key(2), t0 + Duration::from_secs(2)));
        assert!(!arm.press(key(1), t0 + Duration::from_secs(3)));
        // Too late: a first press again.
        assert!(!arm.press(
            key(1),
            t0 + Duration::from_secs(3) + CONFIRM + Duration::from_millis(1)
        ));
        // Cleared (Esc, another command sent): the next press asks again.
        assert!(!arm.press(key(5), t0 + Duration::from_secs(20)));
        assert!(arm.waiting());
        arm.clear();
        assert!(!arm.waiting());
        assert!(
            !arm.press(key(5), t0 + Duration::from_secs(20)),
            "asks again"
        );
        // The wait lasts exactly as long as the CONFIRM flash shows.
        assert_eq!(CONFIRM, crate::trading::FLASH);
    }
}
