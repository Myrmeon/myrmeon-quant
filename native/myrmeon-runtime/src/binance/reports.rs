use super::{invalid, NativeOrder, Scope};
use myrmeon_core::error::Result;
use myrmeon_core::event::{VenueReport, VenueReportKind as Kind};
use myrmeon_core::fixed::{Cash, Price, Qty};
use myrmeon_core::ids::{AssetId, Product, Side};
use myrmeon_core::json::Json;
use myrmeon_core::time::LogicalTime;
use std::collections::BTreeMap;

// Closed set of definitive placement failures. -2010 also covers duplicate
// client IDs. Only this exact Spot refusal disambiguates the balance case.
pub(super) fn rejection_reason(product: Product, code: i64, body: &Json) -> Option<&'static str> {
    Some(match code {
        -1013 => "INVALID_REQUEST",
        -1021 => "INVALID_TIMESTAMP",
        -1022 => "INVALID_SIGNATURE",
        -1100 | -1102 => "INVALID_PARAMETER",
        -1111 => "INVALID_PRECISION",
        -1116 => "INVALID_ORDER_TYPE",
        -1121 => "INVALID_SYMBOL",
        -2010 if product == Product::Spot && body.get("msg").and_then(Json::as_str)
            == Some("Account has insufficient balance for requested action.") => "INSUFFICIENT_BALANCE",
        -2014 | -2015 => "CREDENTIAL_OR_PERMISSION",
        -2019 => "INSUFFICIENT_MARGIN",
        -2021 => "WOULD_TRIGGER_IMMEDIATELY",
        -2022 => "REDUCE_ONLY_REJECTED",
        -4061 => "POSITION_SIDE_MISMATCH",
        -4062 => "REDUCE_ONLY_CONFLICT",
        -4120 => "ORDER_TYPE_UNSUPPORTED",
        _ => return None,
    })
}

// A verified REJECTED order status proves rejection independently of its code.
fn status_rejection(product: Product, body: &Json) -> String {
    match body.int_field("code") {
        Ok(code) if code < 0 => format!("binance:reject:{code}:{}", rejection_reason(product, code, body).unwrap_or("ORDER_REJECTED")),
        _ => "binance:reject:NONE:ORDER_REJECTED".into(),
    }
}

fn id(value: &Json, key: &str) -> Result<i64> {
    let n = value.int_field(key)?;
    if n < 0 {
        return Err(invalid("negative native identity"));
    }
    Ok(n)
}

pub(super) fn time_ns(ms: i64) -> Result<i64> {
    if ms < 0 {
        return Err(invalid("negative Binance timestamp"));
    }
    ms.checked_mul(1_000_000)
        .ok_or_else(|| invalid("invalid Binance timestamp"))
}

// Accept extra trailing decimal zeroes, but never round an external fill into the kernel.
pub(super) fn decimal<'a>(value: &'a Json, key: &str) -> Result<&'a str> {
    let s = value.str_field(key)?;
    if let Some((_, fraction)) = s.split_once('.') {
        if fraction.len() > 8 {
            return Ok(s.trim_end_matches('0'));
        }
    }
    Ok(s)
}

#[derive(Clone, PartialEq)]
struct Fill {
    id: i64,
    allocation: bool,
    qty: Qty,
    price: Price,
    fee: Cash,
    asset: AssetId,
    ns: i64,
    native_time: bool,
    gross_quote: Option<Cash>,
    completed_order: bool,
}

impl Fill {
    fn parse(value: &Json, native_id_field: &str, ns: i64, order: &NativeOrder, working_price: Option<Price>) -> Result<Self> {
        let fill = Self {
            id: id(value, native_id_field)?,
            allocation: native_id_field == "allocationId",
            qty: Qty::parse(decimal(value, "qty")?)?,
            price: Price::parse(decimal(value, "price")?)?,
            fee: Cash::parse(decimal(value, "commission")?)?,
            asset: AssetId::new(value.str_field("commissionAsset")?)?,
            ns,
            native_time: matches!(native_id_field, "id" | "allocationId"),
            gross_quote: None,
            completed_order: false,
        };
        if !fill.qty.is_positive()
            || !fill.price.is_positive()
            || fill.fee.is_negative()
            || working_price.is_some_and(|limit| match order.side {
                Side::Buy => fill.price > limit,
                Side::Sell => fill.price < limit,
            })
        {
            return Err(invalid("invalid execution or price outside approved limit"));
        }
        Ok(fill)
    }
    fn same_trade(&self, other: &Self) -> bool {
        // FULL uses order transactTime. myTrades supplies the native trade time.
        self.qty == other.qty
            && self.price == other.price
            && self.fee == other.fee
            && self.asset == other.asset
            && self.gross_quote.zip(other.gross_quote).is_none_or(|(a,b)|a==b)
            && (!self.native_time || !other.native_time || self.ns == other.ns)
    }
}

pub(super) struct Tracker {
    pub order: NativeOrder,
    pub native_id: Option<i64>,
    pub algo_id: Option<i64>,
    pub list_id: Option<i64>,
    pub children: Vec<Tracker>,
    pub cumulative: Qty,
    pub accounted: Qty,
    pub terminal: bool,
    pub unknown_reported: bool,
    pub trade_cursor: Option<i64>,
    pub allocation_cursor: Option<i64>,
    pub allocation_scan_done: bool,
    pub child_cursor: usize,
    fills: BTreeMap<(bool, i64), Fill>,
    missing_trade_times: usize,
    pub terminal_status: Option<(Kind, Qty)>,
    close_child_qty: Option<Qty>,
    working_price: Option<Price>,
    awaiting_working_price_report: Option<(i64, Qty)>,
    deferred_terminal: Option<VenueReport>,
}

impl Tracker {
    pub fn new(order: NativeOrder) -> Self {
        Self {
            order,
            native_id: None,
            algo_id: None,
            list_id: None,
            children: Vec::new(),
            cumulative: Qty::ZERO,
            accounted: Qty::ZERO,
            terminal: false,
            unknown_reported: false,
            trade_cursor: None, allocation_cursor: None, allocation_scan_done: false, child_cursor: 0,
            fills: BTreeMap::new(),
            missing_trade_times: 0,
            terminal_status: None,
            close_child_qty: None,
            working_price: None,
            awaiting_working_price_report: None,
            deferred_terminal: None,
        }
    }

    pub fn restore_identity(&mut self, durable_id: &str) -> Result<()> {
        let value = if self.order.terms.algo {
            durable_id.strip_prefix("algo:").ok_or_else(|| invalid("invalid durable Binance algo order ID"))?
        } else if let Some(kind) = self.order.terms.list_kind() {
            durable_id.split_once(':').filter(|(tag, _)| *tag == kind.tag()).map(|(_, id)| id)
                .ok_or_else(|| invalid("invalid durable Binance order list ID"))?
        } else {
            durable_id
        };
        let value: i64 = value.parse().map_err(|_| invalid("invalid durable Binance order ID"))?;
        if value < 0 {
            return Err(invalid("negative durable Binance order ID"));
        }
        if self.order.terms.algo {
            self.algo_id = Some(value);
        } else if self.order.terms.list_kind().is_some() {
            self.list_id = Some(value);
        } else {
            self.native_id = Some(value);
        }
        Ok(())
    }

    pub fn algo_response(
        &mut self, scope: &Scope, body: &Json, reports: &mut Vec<VenueReport>,
    ) -> Result<()> {
        let (algo_id, child) = self.algo_link(body)?;
        let ns = time_ns(body.int_field("updateTime").or_else(|_| body.int_field("createTime"))?)?;
        let terminal = match (body.str_field("algoStatus")?, child) {
            ("NEW" | "TRIGGERING", None) => None,
            ("CANCELED", None) if body.get("actualOrderId").is_some() => Some(Kind::Canceled),
            ("EXPIRED" | "EXPIRED_IN_MATCH", None) if body.get("actualOrderId").is_some() => Some(Kind::Expired),
            ("REJECTED", None) if body.get("actualOrderId").is_some() => Some(Kind::Rejected),
            ("TRIGGERING" | "TRIGGERED" | "FINISHED" | "EXPIRED" | "CANCELED", Some(_)) => None,
            _ => return Err(invalid("unresolved Binance algo status")),
        };
        let first = self.algo_id.is_none();
        self.algo_id = Some(algo_id);
        self.native_id = child;
        if first && terminal != Some(Kind::Rejected) {
            let mut report = self.report(scope, Kind::Accepted, ns, "binance:algo-order");
            if self.order.terms.approved.price_match.is_some() || self.order.terms.close_position() {
                report.price = Price::ZERO;
            }
            reports.push(report);
        }
        // Only an untriggered terminal parent can settle the order with zero fills.
        // Once a child exists, use its authoritative order/trade records.
        if let Some(kind) = terminal {
            if self.terminal_status.is_none() {
                let mut report = self.report(scope, kind, ns, "binance:algo-order");
                if kind == Kind::Rejected {
                    report.provenance = status_rejection(scope.product, body);
                }
                reports.push(report);
            }
            self.terminal = true;
            self.terminal_status = Some((kind, Qty::ZERO));
        }
        Ok(())
    }

    pub fn algo_link(&self, body: &Json) -> Result<(i64, Option<i64>)> {
        let algo_id = id(body, "algoId")?;
        let terms = &self.order.terms;
        let approved = &terms.approved;
        if self.algo_id.is_some_and(|prior| prior != algo_id)
            || body.str_field("clientAlgoId")? != self.order.client.as_str()
            || body.str_field("algoType")? != "CONDITIONAL"
            || body.str_field("symbol")? != self.order.instrument.as_str()
            || body.str_field("side")? != self.order.side.as_str()
            || body.str_field("positionSide")? != terms.position_side.as_str()
            || body.bool_field("closePosition")? != terms.close_position()
            || body.str_field("orderType")? != approved.order_type
            || approved.time_in_force.as_deref().is_some_and(|tif| body.str_field("timeInForce") != Ok(tif))
            || (!terms.close_position() && (!terms.matches_position_intent(body, self.order.reduce_only)
                || Qty::parse(decimal(body, "quantity")?)? != self.order.qty))
            || (terms.priced && Price::parse(decimal(body, "price")?)? != self.order.price)
        {
            return Err(invalid("Binance algo order terms mismatch"));
        }
        if let Some(trigger) = approved.trigger_price {
            if Price::parse(decimal(body, "triggerPrice")?)? != trigger {
                return Err(invalid("Binance algo trigger price mismatch"));
            }
        }
        terms.check_echoes(body, false)?;
        let child = match body.get("actualOrderId") {
            None => None, // The POST ACK omits the child field.
            Some(Json::Str(value)) if value.is_empty() => None,
            Some(Json::Str(value)) => Some(value.parse::<i64>().map_err(|_| invalid("invalid Binance triggered order ID"))?),
            _ => return Err(invalid("invalid Binance triggered order ID")),
        };
        if child.is_some_and(|id| id <= 0) || self.native_id.is_some_and(|prior| Some(prior) != child) {
            return Err(invalid("Binance triggered order identity changed"));
        }
        Ok((algo_id, child))
    }

    pub fn effective_quantity(&self) -> Option<Qty> {
        if self.order.terms.close_position() { self.close_child_qty } else { Some(self.order.qty) }
    }

    // A validated open status can restore an already identified order
    // after a transient read failure. Never infer settlement from an ACK.
    pub fn confirm_recovered_status(&mut self, scope: &Scope, reports: &mut Vec<VenueReport>) {
        if !self.unknown_reported || self.terminal || self.needs_trade_page()
            || self.cumulative != self.accounted { return; }
        let mut ack = self.report(scope, Kind::Accepted, crate::jsonutil::now_ns(), "binance:reconciled-open");
        if ack.venue_order_id.is_empty() { return; }
        if !self.order.terms.priced { ack.price = Price::ZERO; }
        if !reports.iter().any(|r| r.kind == Kind::Accepted && r.venue_order_id == ack.venue_order_id) {
            reports.push(ack);
        }
        self.unknown_reported = false;
    }

    pub fn flush_confirmed_reports(&mut self, scope: &Scope, reports: &mut Vec<VenueReport>) {
        if let Some((ns, cumulative)) = self.awaiting_working_price_report {
            if self.accounted >= cumulative {
                // Settle executions covered by the lookup before repricing any
                // residual exposure under the same durable logical order.
                self.awaiting_working_price_report = None;
                let mut report = self.report(scope, Kind::Accepted, ns, "binance:query-working-price");
                report.price = self.working_price.unwrap_or(Price::ZERO);
                reports.push(report);
            }
        }
        if self.accounted == self.cumulative {
            reports.extend(self.deferred_terminal.take());
        }
    }

    fn fill_limit(&self) -> Option<Price> {
        self.working_price.or_else(|| self.order.terms.priced.then_some(self.order.price))
    }

    pub fn complete(&self) -> bool {
        self.terminal && self.deferred_terminal.is_none() && self.awaiting_working_price_report.is_none()
            && !self.needs_trade_page()
    }

    /// Build the recovery witness from the same validated terminal facts used by the
    /// live monitor. The caller must have collected `reports` from this Tracker
    /// (including `flush_confirmed_reports`) before turning it into a witness.
    pub(super) fn terminal_witness(
        &self,
        scope: &Scope,
        reports: &[VenueReport],
    ) -> Result<Option<crate::venue::VenueTerminalWitness>> {
        if !self.terminal {
            return Ok(None);
        }
        let (kind, cumulative) = match self.terminal_status {
            Some((kind, cumulative)) => {
                if cumulative != self.cumulative {
                    return Err(invalid("Binance terminal cumulative changed"));
                }
                (kind, cumulative)
            }
            None => {
                // Spot order lists become terminal as one logical order without
                // setting Tracker::terminal_status. Their emitted terminal-kind
                // report is authoritative and tracked.cumulative is the sum of
                // all completed legs.
                let kind = reports
                    .iter()
                    .rev()
                    .find(|report| report.kind.is_terminal())
                    .map(|report| report.kind)
                    .ok_or_else(|| invalid("Binance completed order has no terminal report"))?;
                (kind, self.cumulative)
            }
        };
        let report = match kind {
            Kind::Filled => reports.iter().rev().find(|report| {
                report.kind == Kind::Filled && report.native_trade_id.is_some()
            }),
            Kind::Canceled | Kind::Expired | Kind::Rejected => reports
                .iter()
                .rev()
                .find(|report| report.kind == kind),
            _ => None,
        }.cloned().ok_or_else(|| invalid("Binance completed order has no terminal witness report"))?;
        if report.instrument != self.order.instrument
            || report.client_order_id != self.order.client.as_str()
            || report.venue != scope.venue
            || report.account != scope.account
        {
            return Err(invalid("Binance terminal witness scope mismatch"));
        }
        let valid = match kind {
            Kind::Filled => cumulative.is_positive() && report.qty <= cumulative,
            Kind::Canceled | Kind::Expired => report.qty == cumulative,
            Kind::Rejected => cumulative.is_zero() && report.qty.is_zero(),
            _ => false,
        };
        if !valid {
            return Err(invalid("Binance terminal witness conflicts with its cumulative fills"));
        }
        Ok(Some(crate::venue::VenueTerminalWitness {
            report,
            cumulative_qty: cumulative,
            product: scope.product,
        }))
    }

    pub fn needs_trade_page(&self) -> bool {
        // On a quote-sized market order, the final base quantity becomes known
        // only with the terminal execution state.
        if self.order.terms.approved.quote_order_qty.is_some() && !self.terminal {
            return false;
        }
        self.accounted < self.cumulative || self.missing_trade_times > 0
    }

    pub fn report(&self, scope: &Scope, kind: Kind, ns: i64, provenance: &str) -> VenueReport {
        VenueReport {
            gross_quote: None,
            venue: scope.venue.clone(),
            account: scope.account.clone(),
            instrument: self.order.instrument.clone(),
            venue_order_id: if let Some(kind) = self.order.terms.list_kind() {
                self.list_id.map(|id| format!("{}:{id}", kind.tag()))
            } else {
                self.algo_id.map(|id| format!("algo:{id}")).or_else(|| self.native_id.map(|id| id.to_string()))
            }.unwrap_or_default(),
            client_order_id: self.order.client.as_str().into(),
            native_trade_id: None,
            kind,
            qty: Qty::ZERO,
            price: self.order.price,
            fee: Cash::ZERO,
            fee_asset: scope.quote.clone(),
            time: LogicalTime::new(scope.timeline.clone(), ns),
            provenance: provenance.into(),
        }
    }

    pub fn order_response(
        &mut self,
        scope: &Scope,
        body: &Json,
        reports: &mut Vec<VenueReport>,
    ) -> Result<()> {
        if self.order.terms.algo {
            self.algo_response(scope, body, reports)
        } else if self.order.terms.list_kind().is_some() {
            super::order_list::observe_list(self, scope, body, false, reports)
        } else {
            self.order_state(scope, body, reports, false)
        }
    }

    pub fn order_query_response(
        &mut self,
        scope: &Scope,
        body: &Json,
        reports: &mut Vec<VenueReport>,
    ) -> Result<()> {
        self.order_state(scope, body, reports, true)
    }

    fn order_state(
        &mut self,
        scope: &Scope,
        body: &Json,
        reports: &mut Vec<VenueReport>,
        signed_lookup: bool,
    ) -> Result<()> {
        let client = body.str_field("clientOrderId")?;
        let terms = &self.order.terms;
        let approved = &terms.approved;
        // The signed algo lookup establishes the matching engine child by ID.
        // Binance generates its client ID independently of the parent clientAlgoId.
        let child = signed_lookup && terms.algo && self.native_id.is_some();
        let canceled_spot = signed_lookup
            && scope.product == Product::Spot
            && body.str_field("status").ok() == Some("CANCELED")
            && client == super::spot_cancel_id(&self.order.client);
        if self.list_id.is_some_and(|id| body.int_field("orderListId") != Ok(id)) {
            return Err(invalid("Binance child order is outside the approved OCO list"));
        }
        let canceled_list_leg = signed_lookup && self.list_id.is_some()
            && matches!(body.str_field("status"), Ok("CANCELED" | "EXCHANGE_CANCELED" | "EXPIRED"));
        if body.str_field("symbol")? != self.order.instrument.as_str()
            || (client != self.order.client.as_str() && !canceled_spot && !child && !canceled_list_leg)
        {
            return Err(invalid("Binance order response identity mismatch"));
        }
        let order_id = id(body, "orderId")?;
        if self.native_id.is_some_and(|v| v != order_id) {
            return Err(invalid("Binance native order identity changed"));
        }
        let ns = time_ns(
            body.get("transactTime")
                .or_else(|| body.get("updateTime"))
                .or_else(|| body.get("time"))
                .and_then(Json::as_i64)
                .ok_or_else(|| invalid("missing native order time"))?,
        )?;
        let price_matched = scope.product == Product::Perpetual && approved.price_match.is_some();
        if price_matched && !signed_lookup {
            // A placement response establishes identity only. A signed order lookup
            // must establish the working price before any execution is accounted.
            self.accept(scope, order_id, ns, true, reports);
            return Ok(());
        }
        let status = body
            .get("status")
            .map(|_| body.str_field("status"))
            .transpose()?;
        if signed_lookup && status.is_none() {
            return Err(invalid("signed order lookup missing status"));
        }
        if let Some(status) = status {
            let quote_sized = approved.quote_order_qty.is_some();
            let cumulative = Qty::parse(decimal(body, "executedQty")?)?;
            let close_child = child && terms.close_position();
            let working_price = if price_matched && status != "REJECTED" {
                let price = Price::parse(decimal(body, "price")?)?;
                if price.is_positive() {
                    if self.working_price.is_some_and(|prior| prior != price) {
                        return Err(invalid("USD-M working price changed"));
                    }
                    Some(price)
                } else if cumulative == Qty::ZERO && self.working_price.is_none()
                    && matches!(status, "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH") {
                    None
                } else {
                    return Err(invalid("unconfirmed USD-M working price"));
                }
            } else {
                None
            };
            let requested = if close_child {
                let actual = Qty::parse(decimal(body, "origQty")?)?;
                if self.close_child_qty.is_some_and(|prior| prior != actual) {
                    return Err(invalid("Binance close child quantity changed"));
                }
                actual
            } else {
                self.order.qty
            };
            let expected_type = if child {
                if terms.limit_type { "LIMIT" } else { "MARKET" }
            } else {
                approved.order_type.as_str()
            };
            if body.str_field("side")? != self.order.side.as_str()
                || body.str_field("type")? != expected_type
                || approved.time_in_force.as_deref().is_some_and(|tif| body.str_field("timeInForce") != Ok(tif))
                || (!quote_sized && !close_child && Qty::parse(decimal(body, "origQty")?)? != requested)
                || (terms.priced && Price::parse(decimal(body, "price")?)? != self.order.price)
            {
                return Err(invalid("Binance order response terms mismatch"));
            }
            if let Some(principal) = approved.quote_order_qty {
                if Cash::parse(decimal(body, "origQuoteOrderQty")?)? != principal {
                    return Err(invalid("Binance market quote principal mismatch"));
                }
            }
            if scope.product == Product::Spot {
                if let Some(trigger) = approved.trigger_price {
                    if (signed_lookup || body.get("stopPrice").is_some())
                        && Price::parse(decimal(body, "stopPrice")?)? != trigger
                    {
                        return Err(invalid("Binance Spot trigger price mismatch"));
                    }
                }
            }
            if !child {
                terms.check_echoes(body, scope.product == Product::Spot)?;
            }
            if scope.product == Product::Perpetual {
                let position = body.str_field("positionSide")?;
                if position != terms.position_side.as_str() || (!close_child && !terms.matches_position_intent(body, self.order.reduce_only)) {
                    return Err(invalid("USD-M position intent mismatch"));
                }
            }
            let terminal = match status {
                "NEW" | "PENDING_NEW" if cumulative == Qty::ZERO => None,
                "PARTIALLY_FILLED" if cumulative.is_positive() && (quote_sized || cumulative < requested) => {
                    None
                }
                "FILLED" if cumulative.is_positive() && (quote_sized || cumulative == requested) => Some(Kind::Filled),
                "PENDING_CANCEL" => None,
                "EXPIRED" | "EXPIRED_IN_MATCH" => Some(Kind::Expired),
                "CANCELED" | "EXCHANGE_CANCELED" => Some(Kind::Canceled),
                "REJECTED" if cumulative == Qty::ZERO => Some(Kind::Rejected),
                _ => return Err(invalid("unsupported or inconsistent native order status")),
            };
            if cumulative < self.cumulative
                || (!quote_sized && cumulative > requested)
                || self
                    .terminal_status
                    .is_some_and(|seen| Some(seen) != terminal.map(|k| (k, cumulative)))
            {
                return Err(invalid("inconsistent cumulative or terminal native state"));
            }
            let fills = match body.get("fills") {
                Some(Json::Array(_)) if quote_sized || approved.sor == Some(true) => Vec::new(),
                Some(Json::Array(rows)) if scope.product == Product::Spot => rows
                    .iter()
                    .map(|r| Fill::parse(r, "tradeId", ns, &self.order, self.fill_limit()))
                    .collect::<Result<Vec<_>>>()?,
                None => Vec::new(),
                _ => return Err(invalid("invalid Binance fills array")),
            };
            self.validate_fills(&fills, cumulative)?;
            self.accept(scope, order_id, ns, terminal != Some(Kind::Rejected), reports);
            if self.working_price.is_none() && working_price.is_some() {
                self.working_price = working_price;
                self.awaiting_working_price_report = Some((ns, cumulative));
            }
            if close_child && self.close_child_qty.is_none() {
                self.close_child_qty = Some(requested);
                let mut report = self.report(scope, Kind::Accepted, ns, "binance:close-child");
                report.price = Price::ZERO;
                report.qty = requested;
                reports.push(report);
            }
            self.cumulative = cumulative;
            self.install(scope, fills, reports)?;
            if let Some(kind) = terminal {
                if self.terminal_status.is_none() && kind != Kind::Filled {
                    let mut report = self.report(scope, kind, ns, "binance:order");
                    if kind == Kind::Rejected {
                        report.provenance = status_rejection(scope.product, body);
                    }
                    report.qty = cumulative;
                    if (close_child || price_matched) && self.accounted < cumulative {
                        self.deferred_terminal = Some(report);
                    } else {
                        reports.push(report);
                    }
                }
                self.terminal = true;
                self.terminal_status = Some((kind, cumulative));
            }
        } else {
            // An ACK establishes identity. It says nothing about cumulative or fills.
            self.accept(scope, order_id, ns, true, reports);
        }
        Ok(())
    }

    fn accept(
        &mut self,
        scope: &Scope,
        id: i64,
        ns: i64,
        emit: bool,
        reports: &mut Vec<VenueReport>,
    ) {
        let first = self.native_id.is_none();
        self.native_id = Some(id);
        if first && emit {
            let mut report = self.report(scope, Kind::Accepted, ns, "binance:order");
            if scope.product == Product::Perpetual && !self.order.terms.priced {
                report.price = Price::ZERO;
            }
            reports.push(report);
        }
    }

    fn validate_fills(&self, fills: &[Fill], cumulative: Qty) -> Result<()> {
        let mut page = BTreeMap::new();
        let mut qty = self.accounted;
        for fill in fills {
            let key = (fill.allocation, fill.id);
            if let Some(prior) = self
                .fills
                .get(&key)
                .or_else(|| page.get(&key).copied())
            {
                if !fill.same_trade(prior) {
                    return Err(invalid("conflicting Binance trade identity"));
                }
            } else {
                qty = qty.checked_add(fill.qty)?;
                page.insert(key, fill);
            }
        }
        if qty > cumulative {
            return Err(invalid("trades exceed native cumulative execution"));
        }
        Ok(())
    }

    fn install(
        &mut self,
        scope: &Scope,
        fills: Vec<Fill>,
        reports: &mut Vec<VenueReport>,
    ) -> Result<()> {
        for mut fill in fills {
            let key = (fill.allocation, fill.id);
            if let Some(stored) = self.fills.get(&key) {
                if stored.native_time || !fill.native_time { continue; }
                // Same economic fact. Upgrade only the timestamp evidence. The Core
                // receives the same scoped trade identity and original fill kind.
                fill.completed_order = stored.completed_order;
                self.missing_trade_times -= 1;
            } else {
                self.accounted = self.accounted.checked_add(fill.qty)?;
                fill.completed_order = if self.order.terms.approved.quote_order_qty.is_some() {
                    self.terminal_status == Some((Kind::Filled, self.accounted))
                } else {
                    self.effective_quantity() == Some(self.accounted)
                };
                if !fill.native_time { self.missing_trade_times += 1; }
            }
            let kind = if fill.completed_order {
                Kind::Filled
            } else {
                Kind::PartiallyFilled
            };
            let provenance = match (fill.native_time, scope.product) {
                (true, Product::Spot) if fill.allocation => "binance:myAllocations:allocation-time",
                (false, _) => "binance:spot-full:order-transact-time",
                (true, Product::Spot) => "binance:myTrades:trade-time",
                (true, Product::Perpetual) => "binance:userTrades:trade-time",
                (true, Product::PredictionClaim) => return Err(invalid("unsupported Binance product")),
            };
            let mut r = self.report(scope, kind, fill.ns, provenance);
            r.gross_quote = fill.gross_quote;
            r.native_trade_id = Some(if fill.allocation { format!("sor:{}", fill.id) } else { fill.id.to_string() });
            r.price = fill.price;
            r.qty = fill.qty;
            r.fee = fill.fee;
            r.fee_asset = fill.asset.clone();
            reports.push(r);
            self.fills.insert(key, fill);
        }
        Ok(())
    }

    pub fn trade_page(
        &mut self, scope: &Scope, body: &Json, reports: &mut Vec<VenueReport>,
    ) -> Result<Option<i64>> {
        self.fill_page(scope, body, reports, false)
    }

    pub fn allocation_page(
        &mut self, scope: &Scope, body: &Json, reports: &mut Vec<VenueReport>,
    ) -> Result<Option<i64>> {
        self.fill_page(scope, body, reports, true)
    }

    fn fill_page(
        &mut self, scope: &Scope, body: &Json, reports: &mut Vec<VenueReport>, allocation: bool,
    ) -> Result<Option<i64>> {
        let order_id = self
            .native_id
            .ok_or_else(|| invalid("missing native order identity"))?;
        let rows = body
            .as_array()
            .ok_or_else(|| invalid("invalid Binance trade page"))?;
        let mut fills = Vec::with_capacity(rows.len());
        let mut last_id = None;
        for row in rows {
            if allocation && (row.str_field("allocationType")? != "SOR" || row.bool_field("isAllocator")?) {
                return Err(invalid("Binance allocation is not a trade for the submitted order"));
            }
            let correct_side = match scope.product {
                Product::PredictionClaim => return Err(invalid("unsupported Binance product")),
                Product::Spot => row.bool_field("isBuyer")? == (self.order.side == Side::Buy),
                Product::Perpetual => {
                    row.str_field("side")? == self.order.side.as_str()
                        && row.str_field("positionSide")? == self.order.terms.position_side.as_str()
                }
            };
            if !correct_side
                || row.str_field("symbol")? != self.order.instrument.as_str()
                || id(row, "orderId")? != order_id
            {
                return Err(invalid("Binance trade does not match order scope"));
            }
            let key = if allocation { "allocationId" } else { "id" };
            let mut fill = Fill::parse(row, key, time_ns(row.int_field("time")?)?, &self.order, self.fill_limit())?;
            if scope.product == Product::Spot && (scope.live || self.order.terms.approved.quote_order_qty.is_some() || self.order.terms.approved.sor == Some(true)) {
                let amount = Cash::parse(decimal(row,"quoteQty")?)?;
                if !amount.is_positive() { return Err(invalid("Binance trade has no positive quote consideration")); }
                fill.gross_quote=Some(amount);
            }
            if last_id.is_some_and(|last| last > fill.id) {
                return Err(invalid("unordered Binance trade page"));
            }
            last_id = Some(fill.id);
            fills.push(fill);
        }
        self.validate_fills(&fills, self.cumulative)?;
        self.install(scope, fills, reports)?;
        if rows.len() == 1000 {
            Ok(last_id.and_then(|id| id.checked_add(1)))
        } else {
            Ok(None)
        }
    }
}
