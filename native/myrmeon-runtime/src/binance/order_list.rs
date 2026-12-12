//! Observe signed Spot order lists and reconcile every leg under the approved
//! group's durable identity. Contingent siblings share one quantity reservation.
use super::{
    invalid, spot_cancel_id, Client, FirstWrite, Method, NativeOrder, OrderTerms, RequestSpec,
    Scope, Tracker,
};
use myrmeon_core::error::Result;
use myrmeon_core::event::{VenueReport, VenueReportKind as Kind};
use myrmeon_core::fixed::Qty;
use myrmeon_core::ids::{ClientOrderId, Digest, Product};
use myrmeon_core::json::Json;
use myrmeon_core::native_order::{NativeOrder as CoreOrder, OcoLeg};
use std::io;

pub(super) const OCO_PATH: &str = "/api/v3/orderList/oco";
pub(super) const LIST_PATH: &str = "/api/v3/orderList";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ListKind {
    Oco,
    Oto,
    Otoco,
}

impl ListKind {
    pub fn get(order_type: &str) -> Option<Self> {
        match order_type {
            "OCO" => Some(Self::Oco),
            "OTO" => Some(Self::Oto),
            "OTOCO" => Some(Self::Otoco),
            _ => None,
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Oco => "oco",
            Self::Oto => "oto",
            Self::Otoco => "otoco",
        }
    }

    fn response_contingency(self) -> &'static str {
        match self {
            Self::Oco => "OCO",
            Self::Oto | Self::Otoco => "OTO",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Oco => OCO_PATH,
            Self::Oto => "/api/v3/orderList/oto",
            Self::Otoco => "/api/v3/orderList/otoco",
        }
    }
}

struct Leg<'a> {
    terms: &'a OcoLeg,
    qty: Qty,
    role: &'static str,
    fields: [&'static str; 7],
}

fn approved_legs(order: &NativeOrder) -> Result<Vec<Leg<'_>>> {
    let terms = &order.terms.approved;
    let kind = order
        .terms
        .list_kind()
        .ok_or_else(|| invalid("expected native Spot order list"))?;
    let mut legs = Vec::new();
    if kind != ListKind::Oco {
        legs.push(Leg {
            terms: terms
                .working
                .as_deref()
                .ok_or_else(|| invalid("missing working order list leg"))?,
            qty: terms
                .working_qty
                .ok_or_else(|| invalid("missing working order list quantity"))?,
            role: "working",
            fields: [
                "workingType",
                "workingClientOrderId",
                "workingPrice",
                "workingTimeInForce",
                "workingStopPrice",
                "workingTrailingDelta",
                "workingIcebergQty",
            ],
        });
    }
    let qty = if kind == ListKind::Oco {
        order.qty
    } else {
        terms
            .pending_qty
            .ok_or_else(|| invalid("missing pending order list quantity"))?
    };
    if kind == ListKind::Oto {
        legs.push(Leg {
            terms: terms
                .pending
                .as_deref()
                .ok_or_else(|| invalid("missing pending order list leg"))?,
            qty,
            role: "pending",
            fields: [
                "pendingType",
                "pendingClientOrderId",
                "pendingPrice",
                "pendingTimeInForce",
                "pendingStopPrice",
                "pendingTrailingDelta",
                "pendingIcebergQty",
            ],
        });
    } else {
        let above = terms
            .above
            .as_deref()
            .ok_or_else(|| invalid("missing above order list leg"))?;
        let below = terms
            .below
            .as_deref()
            .ok_or_else(|| invalid("missing below order list leg"))?;
        let (above_keys, below_keys) = if kind == ListKind::Oco {
            (
                [
                    "aboveType",
                    "aboveClientOrderId",
                    "abovePrice",
                    "aboveTimeInForce",
                    "aboveStopPrice",
                    "aboveTrailingDelta",
                    "aboveIcebergQty",
                ],
                [
                    "belowType",
                    "belowClientOrderId",
                    "belowPrice",
                    "belowTimeInForce",
                    "belowStopPrice",
                    "belowTrailingDelta",
                    "belowIcebergQty",
                ],
            )
        } else {
            (
                [
                    "pendingAboveType",
                    "pendingAboveClientOrderId",
                    "pendingAbovePrice",
                    "pendingAboveTimeInForce",
                    "pendingAboveStopPrice",
                    "pendingAboveTrailingDelta",
                    "pendingAboveIcebergQty",
                ],
                [
                    "pendingBelowType",
                    "pendingBelowClientOrderId",
                    "pendingBelowPrice",
                    "pendingBelowTimeInForce",
                    "pendingBelowStopPrice",
                    "pendingBelowTrailingDelta",
                    "pendingBelowIcebergQty",
                ],
            )
        };
        // Preserve the deterministic identifiers used by installed OCO lists.
        legs.push(Leg {
            terms: above,
            qty,
            role: "true",
            fields: above_keys,
        });
        legs.push(Leg {
            terms: below,
            qty,
            role: "false",
            fields: below_keys,
        });
    }
    Ok(legs)
}

fn leg_id(parent: &ClientOrderId, kind: ListKind, role: &str) -> Result<ClientOrderId> {
    let digest =
        Digest::of(format!("myrmeon:binance:{}:{}:{role}", kind.tag(), parent.as_str()).as_bytes());
    ClientOrderId::from_encoded(&format!("ol{}", &digest.hex()[..30]))
}

pub(super) fn place(order: &NativeOrder) -> Result<RequestSpec> {
    let kind = order
        .terms
        .list_kind()
        .ok_or_else(|| invalid("expected native Spot order list"))?;
    let mut fields = vec![
        ("symbol", order.instrument.as_str().into()),
        ("listClientOrderId", order.client.as_str().into()),
        ("newOrderRespType", "RESULT".into()),
    ];
    if kind == ListKind::Oco {
        fields.extend([
            ("side", order.side.as_str().into()),
            ("quantity", order.qty.to_canonical()),
        ]);
    } else {
        fields.extend([
            ("workingSide", order.side.as_str().into()),
            ("pendingSide", order.side.as_str().into()),
            (
                "workingQuantity",
                order
                    .terms
                    .approved
                    .working_qty
                    .ok_or_else(|| invalid("missing working quantity"))?
                    .to_canonical(),
            ),
            (
                "pendingQuantity",
                order
                    .terms
                    .approved
                    .pending_qty
                    .ok_or_else(|| invalid("missing pending quantity"))?
                    .to_canonical(),
            ),
        ]);
    }
    if let Some(mode) = &order.terms.approved.self_trade_prevention_mode {
        fields.push(("selfTradePreventionMode", mode.clone()));
    }
    for leg in approved_legs(order)? {
        let [order_type, client, price, tif, stop, trailing, iceberg] = leg.fields;
        let terms = leg.terms;
        fields.extend(
            [
                (order_type, Some(terms.order_type.clone())),
                (
                    client,
                    Some(leg_id(&order.client, kind, leg.role)?.as_str().to_owned()),
                ),
                (price, terms.price.map(|price| price.to_canonical())),
                (tif, terms.time_in_force.clone()),
                (stop, terms.trigger_price.map(|price| price.to_canonical())),
                (
                    trailing,
                    terms.trailing_delta.map(|delta| delta.to_string()),
                ),
                (iceberg, terms.iceberg_qty.map(Qty::to_canonical)),
            ]
            .into_iter()
            .filter_map(|(name, value)| value.map(|v| (name, v))),
        );
    }
    Ok(RequestSpec {
        method: Method::POST,
        path: kind.path(),
        fields,
    })
}

pub(super) fn child_orders(order: &NativeOrder) -> Result<Vec<NativeOrder>> {
    let kind = order
        .terms
        .list_kind()
        .ok_or_else(|| invalid("expected native Spot order list"))?;
    approved_legs(order)?
        .into_iter()
        .map(|leg| {
            let terms = OrderTerms::new(
                Product::Spot,
                order.side,
                false,
                Some(CoreOrder {
                    order_type: leg.terms.order_type.clone(),
                    time_in_force: leg.terms.time_in_force.clone(),
                    trigger_price: leg.terms.trigger_price,
                    trailing_delta: leg.terms.trailing_delta,
                    iceberg_qty: leg.terms.iceberg_qty,
                    self_trade_prevention_mode: order
                        .terms
                        .approved
                        .self_trade_prevention_mode
                        .clone(),
                    ..CoreOrder::default()
                }),
            )?;
            if leg
                .terms
                .iceberg_qty
                .is_some_and(|iceberg| iceberg > leg.qty)
            {
                return Err(invalid("iceberg exceeds approved leg quantity"));
            }
            Ok(NativeOrder {
                instrument: order.instrument.clone(),
                client: leg_id(&order.client, kind, leg.role)?,
                side: order.side,
                price: leg.terms.price.unwrap_or(order.price),
                qty: leg.qty,
                reduce_only: false,
                terms,
            })
        })
        .collect()
}

fn link(order: &NativeOrder, body: &Json, alias: bool, known: Option<i64>) -> Result<i64> {
    let list_id = body.int_field("orderListId")?;
    let client = body.str_field("listClientOrderId")?;
    let client_matches = if alias {
        client == spot_cancel_id(&order.client)
    } else {
        client == order.client.as_str()
    };
    if list_id < 0
        || known.is_some_and(|id| id != list_id)
        || body.str_field("symbol")? != order.instrument.as_str()
        || body.str_field("contingencyType")?
            != order
                .terms
                .list_kind()
                .ok_or_else(|| invalid("expected native Spot order list"))?
                .response_contingency()
        || !client_matches
    {
        return Err(invalid("Binance Spot order list list identity mismatch"));
    }
    Ok(list_id)
}

pub(super) fn observe_list(
    tracked: &mut Tracker,
    scope: &Scope,
    body: &Json,
    alias: bool,
    reports: &mut Vec<VenueReport>,
) -> Result<()> {
    let list_id = link(&tracked.order, body, alias, tracked.list_id)?;
    let orders = body
        .get("orders")
        .and_then(Json::as_array)
        .ok_or_else(|| invalid("missing Spot order list legs in list"))?;
    let approved = child_orders(&tracked.order)?;
    if orders.len() != approved.len() {
        return Err(invalid("wrong number of Binance order list legs"));
    }
    let mut children = Vec::with_capacity(approved.len());
    for order in approved {
        let row = orders
            .iter()
            .find(|row| row.str_field("clientOrderId") == Ok(order.client.as_str()))
            .ok_or_else(|| invalid("missing scoped OCO leg"))?;
        let child = row.int_field("orderId")?;
        if child < 0
            || row.str_field("symbol")? != order.instrument.as_str()
            || children
                .iter()
                .any(|prior: &Tracker| prior.native_id == Some(child))
        {
            return Err(invalid("Binance Spot order list leg identity mismatch"));
        }
        let mut leg = Tracker::new(order);
        leg.native_id = Some(child);
        leg.list_id = Some(list_id);
        children.push(leg);
    }
    let ns = super::reports::time_ns(body.int_field("transactionTime")?)?;
    let first = tracked.list_id.is_none();
    tracked.list_id = Some(list_id);
    tracked.children = children;
    if first {
        reports.push(tracked.report(scope, Kind::Accepted, ns, "binance:order-list"));
    }
    Ok(())
}

impl Client {
    pub(super) fn cancel_order_list(
        &self,
        tracked: &Tracker,
        first: &mut FirstWrite<'_>,
    ) -> io::Result<()> {
        let alias = spot_cancel_id(&tracked.order.client);
        let mut fields = vec![
            ("symbol", tracked.order.instrument.as_str().into()),
            ("listClientOrderId", tracked.order.client.as_str().into()),
            ("newClientOrderId", alias),
        ];
        if let Some(id) = tracked.list_id {
            fields.push(("orderListId", id.to_string()));
        }
        let spec = RequestSpec {
            method: Method::DELETE,
            path: LIST_PATH,
            fields,
        };
        let response = self.start(&spec, Some(first))?.read()?;
        self.rate_response(&response);
        if (200..300).contains(&response.status)
            && link(&tracked.order, &response.body, true, tracked.list_id).is_ok()
            && response.body.str_field("listOrderStatus") == Ok("ALL_DONE")
        {
            return Ok(());
        }
        Err(io::Error::other(
            "Binance Spot order list cancel outcome unknown; leg observation remains active",
        ))
    }

    pub(super) fn poll_order_list(
        &self,
        tracked: &mut Tracker,
        reports: &mut Vec<VenueReport>,
    ) -> Result<()> {
        if tracked.children.is_empty() {
            let original = RequestSpec {
                method: Method::GET,
                path: LIST_PATH,
                fields: vec![("origClientOrderId", tracked.order.client.as_str().into())],
            };
            let lookup = self.query_response(original)?;
            if (200..300).contains(&lookup.status) {
                observe_list(tracked, &self.scope, &lookup.body, false, reports)?;
            } else if lookup.body.int_field("code") == Ok(-2013) {
                let key = tracked
                    .list_id
                    .map(|id| ("orderListId", id.to_string()))
                    .unwrap_or_else(|| {
                        ("origClientOrderId", spot_cancel_id(&tracked.order.client))
                    });
                let body = self.read_query(RequestSpec {
                    method: Method::GET,
                    path: LIST_PATH,
                    fields: vec![key],
                })?;
                observe_list(tracked, &self.scope, &body, true, reports)?;
            } else {
                return Err(invalid("Binance Spot order list list lookup unresolved"));
            }
        }
        // Keep the individual authoritative evidence even when the other leg's query fails.
        let mut leg_reports = Vec::new();
        let mut uncertain = false;
        let mut cumulative = Qty::ZERO;
        let count=tracked.children.len();
        if count==0{return Err(invalid("missing order list legs"));}
        let index=tracked.child_cursor % count;
        tracked.child_cursor=(index+1)%count;
        uncertain |= self.poll(&mut tracked.children[index], &mut leg_reports).is_err();
        for child in &tracked.children {
            cumulative = cumulative.checked_add(child.cumulative)?;
        }
        let kind = tracked
            .order
            .terms
            .list_kind()
            .ok_or_else(|| invalid("expected native Spot order list"))?;
        if kind == ListKind::Otoco {
            let pending = tracked.children[1]
                .cumulative
                .checked_add(tracked.children[2].cumulative)?;
            let bound = tracked
                .order
                .terms
                .approved
                .pending_qty
                .ok_or_else(|| invalid("missing pending order list quantity"))?;
            if pending > bound {
                return Err(invalid(
                    "Binance contingent legs exceed the pending reservation",
                ));
            }
        }
        if cumulative > tracked.order.qty {
            return Err(invalid(
                "Binance Spot order list leg executions exceed the shared reservation",
            ));
        }
        tracked.cumulative = cumulative;
        let terminal_time = leg_reports.iter().map(|report| report.time.ticks_ns).max();
        for mut report in leg_reports
            .into_iter()
            .filter(|report| matches!(report.kind, Kind::Filled | Kind::PartiallyFilled))
        {
            tracked.accounted = tracked.accounted.checked_add(report.qty)?;
            report.kind = if tracked.accounted == tracked.order.qty {
                Kind::Filled
            } else {
                Kind::PartiallyFilled
            };
            let list_id = tracked
                .list_id
                .ok_or_else(|| invalid("missing Binance order list ID"))?;
            report.venue_order_id = format!("{}:{list_id}", kind.tag());
            report.client_order_id = tracked.order.client.as_str().into();
            reports.push(report);
        }
        if tracked.children.iter().all(Tracker::complete) && !tracked.terminal {
            tracked.terminal = true;
            if tracked.accounted < tracked.order.qty {
                let kind = if tracked.children.iter().any(|child| {
                    child
                        .terminal_status
                        .is_some_and(|(kind, _)| kind == Kind::Expired)
                }) {
                    Kind::Expired
                } else {
                    Kind::Canceled
                };
                let mut report = tracked.report(
                    &self.scope,
                    kind,
                    terminal_time.unwrap_or_else(crate::jsonutil::now_ns),
                    "binance:order-list",
                );
                report.qty = tracked.accounted;
                reports.push(report);
            }
        }
        if uncertain {
            Err(invalid("Binance Spot order list leg lookup unresolved"))
        } else {
            Ok(())
        }
    }
}
