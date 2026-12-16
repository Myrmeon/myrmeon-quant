use super::*;
use crate::native_order::NativeOrder;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundTerm {
    field: String,
    pub value: Operand,
    min: i128,
    max: i128,
}
impl BoundTerm {
    pub(super) fn parse(row: &Json, template: &NativeOrder) -> Result<Self> {
        row.config_fields("dynamic_term", &["field", "value", "min", "max"])?;
        let term = Self {
            field: row.str_field("field")?.into(),
            value: Operand::from_json(
                row.get("value")
                    .ok_or_else(|| EconError::InvalidInput("missing dynamic value".into()))?,
            )?,
            min: Cash::parse(row.str_field("min")?)?.raw(),
            max: Cash::parse(row.str_field("max")?)?.raw(),
        };
        if term.min <= 0
            || term.min > term.max
            || template.exchange_order_count() != 1
            || !term.permits(template, template)
            || term.apply(template, term.max).is_none()
        {
            return Err(EconError::InvalidInput(
                "invalid dynamic term or template outside approved bounds".into(),
            ));
        }
        Ok(term)
    }
    pub(super) fn json(&self) -> Json {
        Json::object()
            .set("field", Json::str(&self.field))
            .set("value", self.value.to_json())
            .set("min", Json::str(Cash::from_raw(self.min).to_canonical()))
            .set("max", Json::str(Cash::from_raw(self.max).to_canonical()))
    }
    pub(super) fn apply(&self, t: &NativeOrder, x: i128) -> Option<NativeOrder> {
        if !(self.min..=self.max).contains(&x) {
            return None;
        }
        let mut out = t.clone();
        match self.field.as_str() {
            "trigger_price" if t.trigger_price.is_some() => {
                out.trigger_price = Some(Price::from_raw(x.try_into().ok()?))
            }
            "activation_price" if t.activation_price.is_some() => {
                out.activation_price = Some(Price::from_raw(x.try_into().ok()?))
            }
            "callback_rate" if t.callback_rate.is_some() => {
                out.callback_rate = Some(Cash::from_raw(x))
            }
            _ => return None,
        }
        Some(out)
    }
    pub fn permits(&self, template: &NativeOrder, actual: &NativeOrder) -> bool {
        let x = match self.field.as_str() {
            "trigger_price" => actual.trigger_price.map(|p| i128::from(p.raw())),
            "activation_price" => actual.activation_price.map(|p| i128::from(p.raw())),
            "callback_rate" => actual.callback_rate.map(Cash::raw),
            _ => None,
        };
        x.and_then(|v| self.apply(template, v)).as_ref() == Some(actual)
    }
}

#[test]
fn approved_trigger_is_bounded_and_other_terms_are_immutable() {
    let base = NativeOrder {
        order_type: "STOP_LOSS".into(),
        trigger_price: Some(Price::parse("10").unwrap()),
        ..Default::default()
    };
    let row = Json::object()
        .set("field", Json::str("trigger_price"))
        .set("min", Json::str("5"))
        .set("max", Json::str("15"))
        .set("value", Operand::BestBid.to_json());
    let term = BoundTerm::parse(&row, &base).unwrap();
    assert_eq!(BoundTerm::parse(&term.json(), &base).unwrap(), term);
    let mut order = term.apply(&base, 1500000000).unwrap();
    assert!(term.permits(&base, &order));
    assert!(term.apply(&base, 1500000001).is_none());
    order.order_type = "TAKE_PROFIT".into();
    assert!(!term.permits(&base, &order));
    assert!(BoundTerm::parse(&row.set("field", Json::str("callback_rate")), &base).is_err());
}
