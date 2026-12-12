use super::*;
use std::collections::BTreeMap;

pub(crate) fn portfolio(head: &str, view: &Arc<Mutex<serde_json::Value>>) -> Response {
    let Ok(view) = view.lock() else {
        return error("503 Service Unavailable", "status_unavailable");
    };
    let p = &view["portfolio"];
    if !p.is_object() {
        return json_reply(head, unavailable(envelope(&view), "portfolio_not_reported"));
    }
    let mut body = envelope(&view);
    body["capital"] = view["capital"].clone();
    body["sleeves"] = view["sleeves"].clone();
    body["policy"] = p["policy"].clone();
    body["costs"] = p["costs"].clone();
    body["model_led"] = p["model_led"].clone();
    body["cash"] = p["cash"].clone();
    body["equity"] = portfolio_equity(p)
        .map(serde_json::Value::String)
        .unwrap_or(serde_json::Value::Null);
    body["allocations"] = p["allocations"].clone();
    body["high_water"] = p["high_water"].clone();
    body["stopped"] = p["stopped"].clone();
    body["halted"] = p["halted"].clone();
    body["closed"] = p["closed"].clone();
    body["health"] = p["health"].clone();
    body["positions"] = serde_json::json!(held_lots(p, &view["position_origins"]));
    body["fills_count"] = serde_json::json!(p["fills"].as_array().map_or(0, Vec::len));
    body["recorded_fees"] = fill_fees(p)
        .map(serde_json::Value::String)
        .unwrap_or(serde_json::Value::Null);
    body["realised_net_pnl_by_fill"] = view["realised_net_pnl_by_fill"].clone();
    body["fee_policy"] = view["fee_policy"].clone();
    if let Some(risk) = view.get("risk").filter(|value| !value.is_null()) {
        body["risk"] = risk.clone();
    }
    drop(view);
    json_reply(head, body)
}

/// Held lots with the run that opened each one resolved from the book, so the
/// dashboard links a lot to its opening run without replaying its fills. A
/// position records its origin directly; a legacy lot's opening fill carries
/// it, and a book that cannot be read leaves the origin unreported.
fn held_lots(p: &serde_json::Value, origins: &serde_json::Value) -> Vec<serde_json::Value> {
    let mut openings = BTreeMap::new();
    portfolio_positions(p)
        .into_iter()
        .map(|mut lot| {
            let origin = lot["instrument"]["key"]
                .as_str()
                .and_then(|key| origins.get(key))
                .cloned()
                .unwrap_or_else(|| lot["strategy_origin"].clone());
            lot["origin"] = origin;
            lot["opening_fill"] = opening_fill(&lot, p, &mut openings).unwrap_or_default();
            lot
        })
        .collect()
}

/// The fill that took the lot from flat, through partial sales, add-ons,
/// splits and bonuses. The current average cost is not necessarily the price
/// paid on the first fill, and a split or bonus scales that price to the
/// lot's current units. A ledger that does not account for the held units
/// names none. Each sleeve's events are folded once per reply.
fn opening_fill(
    lot: &serde_json::Value,
    p: &serde_json::Value,
    openings: &mut BTreeMap<String, Option<BTreeMap<String, performance::Opening>>>,
) -> Option<serde_json::Value> {
    let key = lot["instrument"]["key"].as_str()?;
    let sleeve = lot["sleeve"].as_str()?;
    let opening = openings
        .entry(sleeve.to_owned())
        .or_insert_with(|| performance::openings(p, sleeve))
        .as_ref()?
        .get(key)?;
    (lot["units"].as_u64() == Some(opening.units))
        .then(|| serde_json::json!({"at":opening.at, "price":opening.price}))
}

pub(crate) fn fills(
    head: &str,
    query: router::Query,
    view: &Arc<Mutex<serde_json::Value>>,
) -> Response {
    let limit = match page_limit(&query, "limit", 100, 500) {
        Ok(limit) => limit,
        Err(reason) => return error("400 Bad Request", reason),
    };
    let offset = match page_offset(&query, "cursor") {
        Ok(offset) => offset,
        Err(reason) => return error("400 Bad Request", reason),
    };
    let Ok(view) = view.lock() else {
        return error("503 Service Unavailable", "status_unavailable");
    };
    let p = &view["portfolio"];
    let Some(fills) = p["fills"].as_array() else {
        return json_reply(head, unavailable(envelope(&view), "fills_not_reported"));
    };
    let total = fills.len();
    let mut body = envelope(&view);
    body["total"] = serde_json::json!(total);
    body["items"] = serde_json::json!(
        fills
            .iter()
            .rev()
            .skip(offset)
            .take(limit)
            .cloned()
            .collect::<Vec<_>>()
    );
    body["next"] = if offset.saturating_add(limit) < total {
        serde_json::json!(offset + limit)
    } else {
        serde_json::Value::Null
    };
    drop(view);
    json_reply(head, body)
}
pub(crate) fn plans(
    head: &str,
    query: router::Query,
    view: &Arc<Mutex<serde_json::Value>>,
) -> Response {
    let Ok(view) = view.lock() else {
        return error("503 Service Unavailable", "status_unavailable");
    };
    let session = view["authorized_session"].as_str().unwrap_or("");
    if query.get("date").is_some_and(|date| date != session) {
        return json_reply(
            head,
            unavailable(envelope(&view), "requested_session_not_loaded"),
        );
    }
    let mut body = envelope(&view);
    let mut planner = view["planner"].clone();
    let mut take = |key: &str| {
        planner
            .as_object_mut()
            .and_then(|fields| fields.remove(key))
            .unwrap_or_default()
    };
    body["actions"] = take("actions");
    body["execution"] = take("execution");
    body["planner"] = planner;
    body["note"] = serde_json::json!(
        "Raw actions and host validation are distinct; execution verdicts are not fills."
    );
    drop(view);
    json_reply(head, body)
}
