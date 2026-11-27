//! Broker-side sibling reservation and the S3 exposures priced by the actor.
use super::{external_entry_symbols, opening_order, pb, pending_entry_orders, HashSet};

/// The exact account-wide S3 exposures used by the actor for slots and open
/// risk. Sorting makes broker response ordering irrelevant. Changes to an
/// order or position require a new admission before co-holding can proceed.
#[derive(Debug, Clone, PartialEq)]
pub struct S3BookProof {
    positions: Vec<pb::ProtoOaPosition>,
    opening_orders: Vec<pb::ProtoOaOrder>,
}

impl S3BookProof {
    pub fn new(positions: &[pb::ProtoOaPosition], orders: &[pb::ProtoOaOrder]) -> Self {
        let mut positions: Vec<_> = positions
            .iter()
            .filter(|p| p.trade_data.label.as_deref() == Some("jiaoyi-s3"))
            .cloned()
            .collect();
        let mut opening_orders: Vec<_> = orders
            .iter()
            .filter(|o| opening_order(o) && o.trade_data.label.as_deref() == Some("jiaoyi-s3"))
            .cloned()
            .collect();
        positions.sort_by_key(|p| p.position_id);
        opening_orders.sort_by_key(|o| o.order_id);
        Self {
            positions,
            opening_orders,
        }
    }

    /// Compare the sizing snapshot to the actual margin book. Only a verified
    /// metals sibling may carry external exposure, which the margin check prices.
    pub(super) fn validate_opening_range(
        &self,
        current: &pb::ProtoOaReconcileRes,
        pairs: &PairBook,
        symbol: i64,
        peer: i64,
    ) -> Result<(), &'static str> {
        if *self != Self::new(&current.position, &current.order)
            || pairs.occupied.contains(&symbol)
            || !self.opening_orders.is_empty()
        {
            return Err("opening range exposure changed or symbol occupied");
        }
        if peer <= 0 || peer == symbol || pairs.metals_peer.is_some_and(|id| id != peer) {
            return Err("opening range sibling identity unknown");
        }
        if !pairs.occupied.contains(&peer) {
            return Ok(());
        }
        if pairs.metals_peer != Some(peer) {
            return Err("opening range sibling reservation active");
        }
        if current
            .position
            .iter()
            .map(|p| &p.trade_data)
            .chain(current.order.iter().map(|o| &o.trade_data))
            .any(|t| t.symbol_id == peer && t.label.as_deref() == Some("jiaoyi-s1"))
        {
            return Err("opening range sibling reserved by S1");
        }
        Ok(())
    }
}

/// A broker position or order that cannot be attributed to accounted S3
/// exposure must still reserve its peer. Closing children sometimes omit the
/// label; their broker position ID and symbol must then identify an S3 parent.
pub fn s3_peer_reservations(
    book: &pb::ProtoOaReconcileRes,
    accounted_order_ids: &HashSet<i64>,
) -> HashSet<i64> {
    let owned = |label: Option<&str>| label == Some("jiaoyi-s3");
    let mut blocked: HashSet<_> = book
        .position
        .iter()
        .filter(|p| !owned(p.trade_data.label.as_deref()))
        .map(|p| p.trade_data.symbol_id)
        .collect();
    for order in &book.order {
        let symbol = order.trade_data.symbol_id;
        let label = order.trade_data.label.as_deref();
        let accounted = if !opening_order(order) {
            (label.is_none_or(str::is_empty) || owned(label))
                && book.position.iter().any(|p| {
                    Some(p.position_id) == order.position_id
                        && p.trade_data.symbol_id == symbol
                        && owned(p.trade_data.label.as_deref())
                })
        } else {
            owned(label) && accounted_order_ids.contains(&order.order_id)
        };
        if !accounted {
            blocked.insert(symbol);
        }
    }
    blocked
}

#[derive(Debug, Clone)]
pub(crate) struct PairBook {
    pub(crate) occupied: HashSet<i64>,
    pub(crate) external: HashSet<i64>,
    pub(crate) metals_peer: Option<i64>,
    pub(crate) accounted_book: Option<S3BookProof>,
    pub(crate) pending_order: Option<(i64, pb::ProtoOaReconcileRes)>,
}

pub(super) fn metals_peer_id(symbols: &pb::ProtoOaSymbolsListRes, entry: i64) -> Option<i64> {
    // Both names and IDs must resolve uniquely on this broker account.
    let unique_id = |name| {
        let mut matches = symbols
            .symbol
            .iter()
            .filter(|s| s.symbol_name.as_deref() == Some(name));
        let id = matches.next()?.symbol_id;
        (id > 0
            && matches.next().is_none()
            && symbols.symbol.iter().filter(|s| s.symbol_id == id).count() == 1)
            .then_some(id)
    };
    let name = symbols
        .symbol
        .iter()
        .find(|s| s.symbol_id == entry)?
        .symbol_name
        .as_deref()?;
    let peer = jiaoyi_core::strategy3::macro_pullback::peer(name)?;
    if !jiaoyi_core::strategy3::macro_pullback::s3_metals_coholding(name, peer)
        || unique_id(name) != Some(entry)
    {
        return None;
    }
    unique_id(peer)
}

impl PairBook {
    pub(super) fn new(
        book: &pb::ProtoOaReconcileRes,
        symbols: &pb::ProtoOaSymbolsListRes,
        entry: i64,
        label: &str,
        accounted_order_ids: &HashSet<i64>,
    ) -> Self {
        let metals_peer = if label == "jiaoyi-s3" {
            metals_peer_id(symbols, entry)
        } else {
            None
        };
        let occupied: HashSet<_> = book
            .position
            .iter()
            .map(|p| p.trade_data.symbol_id)
            .chain(book.order.iter().map(|o| o.trade_data.symbol_id))
            .collect();
        let accounted_book = metals_peer
            .filter(|id| {
                occupied.contains(id)
                    && !s3_peer_reservations(book, accounted_order_ids).contains(id)
                    && pending_entry_orders(book).all(|o| {
                        o.trade_data.label.as_deref() != Some("jiaoyi-s3")
                            || accounted_order_ids.contains(&o.order_id)
                    })
            })
            .map(|_| S3BookProof::new(&book.position, &book.order));
        Self {
            occupied,
            external: external_entry_symbols(book),
            metals_peer,
            accounted_book,
            pending_order: accounted_order_ids
                .iter()
                .next()
                .map(|id| (*id, book.clone())),
        }
    }

    /// A prepared book may still be current at the socket while the durable
    /// ledger has observed a terminal or uncertain open on another session.
    pub(super) async fn revalidate_ledger<L: super::Ledger>(
        &self,
        ledger: &L,
        account: i64,
    ) -> Result<(), String> {
        if let Some((expected, book)) = &self.pending_order {
            let peer = self.metals_peer.ok_or("pending metals identity unknown")?;
            if ledger
                .accounted_s3_peer_order(account, peer, book, 1.0)
                .await?
                == Some(*expected)
            {
                return Ok(());
            }
            return Err("pending metals reservation changed after preparation".into());
        }
        if ledger.margin_has_unresolved_open(account).await? {
            return Err("unresolved entry prevents a reliable margin reservation".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbol(id: i64, name: &str) -> pb::ProtoOaLightSymbol {
        pb::ProtoOaLightSymbol {
            symbol_id: id,
            symbol_name: Some(name.into()),
            ..Default::default()
        }
    }

    fn position() -> pb::ProtoOaPosition {
        pb::ProtoOaPosition {
            position_id: 100,
            position_status: 1,
            trade_data: pb::ProtoOaTradeData {
                symbol_id: 2,
                label: Some("jiaoyi-s3".into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn order(id: i64, symbol_id: i64, label: Option<&str>) -> pb::ProtoOaOrder {
        pb::ProtoOaOrder {
            order_id: id,
            order_type: pb::ProtoOaOrderType::Limit as i32,
            trade_data: pb::ProtoOaTradeData {
                symbol_id,
                label: label.map(str::to_owned),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn metals_exception_requires_two_unique_exact_broker_identities() {
        let mut catalog = pb::ProtoOaSymbolsListRes {
            symbol: vec![symbol(1, "XAUUSD"), symbol(2, "XAGUSD")],
            ..Default::default()
        };
        assert_eq!(metals_peer_id(&catalog, 1), Some(2));
        assert_eq!(metals_peer_id(&catalog, 2), Some(1));
        for ambiguous in [
            symbol(3, "XAUUSD"),
            symbol(1, "NAS100"),
            symbol(3, "XAGUSD"),
            symbol(2, "US500"),
        ] {
            catalog.symbol.push(ambiguous);
            assert_eq!(metals_peer_id(&catalog, 1), None);
            catalog.symbol.pop();
        }
        for (a, b) in [
            ("XAUUSD", "XAGUSD.m"),
            ("SpotCrude", "SpotBrent"),
            ("US500", "NAS100"),
            ("BTCUSD", "ETHUSD"),
        ] {
            catalog.symbol = vec![symbol(1, a), symbol(2, b)];
            assert_eq!(metals_peer_id(&catalog, 1), None);
        }
    }

    #[test]
    fn same_accounted_metals_book_requires_every_opening_and_parent_to_be_proven() {
        let symbols = pb::ProtoOaSymbolsListRes {
            symbol: vec![symbol(1, "XAUUSD"), symbol(2, "XAGUSD")],
            ..Default::default()
        };
        let base = pb::ProtoOaReconcileRes {
            position: vec![position()],
            ..Default::default()
        };
        assert!(
            PairBook::new(&base, &symbols, 1, "jiaoyi-s3", &HashSet::new())
                .accounted_book
                .is_some()
        );
        assert!(
            PairBook::new(&base, &symbols, 1, "jiaoyi-s1", &HashSet::new())
                .accounted_book
                .is_none()
        );
        for label in [
            None,
            Some(""),
            Some("jiaoyi-s1"),
            Some("jiaoyi-s3-other"),
            Some("manual"),
        ] {
            let mut mixed = base.clone();
            mixed.order.push(order(10, 2, label));
            assert!(s3_peer_reservations(&mixed, &[10].into()).contains(&2));
            mixed.order.clear();
            let mut other = position();
            other.position_id += 1;
            other.trade_data.label = label.map(str::to_owned);
            mixed.position.push(other);
            assert!(s3_peer_reservations(&mixed, &HashSet::new()).contains(&2));
        }
        let mut pending = base.clone();
        pending.order.push(order(10, 2, Some("jiaoyi-s3")));
        assert!(
            PairBook::new(&pending, &symbols, 1, "jiaoyi-s3", &HashSet::new())
                .accounted_book
                .is_none()
        );
        assert!(
            PairBook::new(&pending, &symbols, 1, "jiaoyi-s3", &[10].into())
                .accounted_book
                .is_some()
        );
        pending.order.push(order(11, 3, Some("jiaoyi-s3")));
        assert!(
            PairBook::new(&pending, &symbols, 1, "jiaoyi-s3", &[10].into())
                .accounted_book
                .is_none()
        );

        let mut children = base.clone();
        let mut child = order(15, 2, None);
        child.order_type = pb::ProtoOaOrderType::StopLossTakeProfit as i32;
        child.position_id = Some(100);
        children.order.push(child);
        assert!(s3_peer_reservations(&children, &HashSet::new()).is_empty());
        children.order[0].position_id = Some(999);
        assert!(s3_peer_reservations(&children, &HashSet::new()).contains(&2));
        children.order[0].position_id = Some(100);
        children.order[0].trade_data.label = Some("jiaoyi-s1".into());
        assert!(s3_peer_reservations(&children, &HashSet::new()).contains(&2));
        children.order[0].trade_data.label = None;
        children.order[0].trade_data.symbol_id = 3;
        assert!(s3_peer_reservations(&children, &HashSet::new()).contains(&3));
    }
}
