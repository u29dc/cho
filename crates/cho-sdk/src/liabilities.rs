//! Finance-oriented liabilities, status-trust, and reconciliation helpers.

use std::collections::HashMap;

use chrono::{Datelike, NaiveDate, Utc};
use serde_json::{Map, Value};

use crate::api::specs::by_name;
use crate::client::FreeAgentClient;
use crate::error::{ChoSdkError, Result};
use crate::models::{
    DocumentaryEvidence, Pagination, ReconciliationItem, ReconciliationReport,
    ReconciliationSummary, TaxCalendar, TaxCalendarEntry, TaxStatusTrust,
};

/// Calendar assembly options.
#[derive(Debug, Clone, Default)]
pub struct TaxCalendarOptions {
    /// Optional self-assessment user id/url to merge into the calendar.
    pub user: Option<String>,
    /// Optional payroll year override.
    pub payroll_year: Option<i32>,
}

/// Reconciliation options.
#[derive(Debug, Clone)]
pub struct ReconcileOptions {
    /// Optional self-assessment user id/url to merge into the reconciliation set.
    pub user: Option<String>,
    /// Optional payroll year override.
    pub payroll_year: Option<i32>,
    /// Match window around the due date.
    pub match_window_days: i64,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            user: None,
            payroll_year: None,
            match_window_days: 45,
        }
    }
}

fn build_calendar_entry(
    mut raw: Value,
    kind_fn: fn(&Value, &str) -> String,
    kind_fallback: &str,
    label_fallback: &str,
    source_tool: &str,
    can_bank_reconcile: bool,
) -> TaxCalendarEntry {
    let trust = annotate_tax_response(&mut raw);
    let kind = kind_fn(&raw, kind_fallback);
    let label = derive_label(&raw, label_fallback);
    let period_ends_on = extract_first_string(
        &raw,
        &["period_ends_on", "period_end", "ends_on", "year_end"],
    )
    .map(normalize_date_like);
    let due_on = extract_due_date(&raw);
    let amount = extract_amount_string(&raw);
    let classification = classify_event(
        &raw,
        &kind,
        &label,
        period_ends_on.as_deref(),
        due_on.as_deref(),
        amount.as_deref(),
        can_bank_reconcile,
    );

    TaxCalendarEntry {
        kind,
        label,
        source_tool: source_tool.to_string(),
        event_date: classification.event_date,
        event_type: classification.event_type,
        is_cash_obligation: classification.is_cash_obligation,
        is_filing_obligation: classification.is_filing_obligation,
        can_bank_reconcile: classification.can_bank_reconcile,
        period_ends_on,
        due_on,
        amount,
        status_trust: trust,
        raw,
    }
}

fn self_assessment_payment_entries(raw: &Value) -> Vec<TaxCalendarEntry> {
    let label = derive_label(raw, "Self Assessment");
    let period_ends_on = extract_first_string(raw, &["period_ends_on", "period_end", "ends_on"])
        .map(normalize_date_like);
    let base_source = "self-assessment-returns.list";

    let payment_arrays = ["payments", "payment_dates"]
        .iter()
        .filter_map(|key| raw.get(*key).and_then(Value::as_array))
        .collect::<Vec<_>>();

    let mut out = Vec::new();
    for payments in payment_arrays {
        for payment in payments {
            let payment_date = extract_due_date(payment)
                .or_else(|| extract_due_date(raw))
                .or_else(|| period_ends_on.clone());
            let amount = extract_amount_string(payment).or_else(|| extract_amount_string(raw));
            let mut merged = raw.clone();
            if let Value::Object(map) = &mut merged {
                map.insert("payment_record".to_string(), payment.clone());
                if let Some(payment_date) = &payment_date {
                    map.entry("due_on".to_string())
                        .or_insert_with(|| Value::String(payment_date.clone()));
                }
                if let Some(amount) = &amount {
                    map.entry("amount_due".to_string())
                        .or_insert_with(|| Value::String(amount.clone()));
                }
                map.insert(
                    "description".to_string(),
                    Value::String(format!("{label} payment")),
                );
            }
            out.push(build_calendar_entry(
                merged,
                |_value, _fallback| "self-assessment".to_string(),
                "self-assessment",
                "Self Assessment payment",
                base_source,
                false,
            ));
        }
    }

    out
}

#[derive(Debug, Clone)]
struct PaymentCandidate {
    evidence: DocumentaryEvidence,
    normalized_text: String,
    amount: Option<i64>,
    dated_on: Option<NaiveDate>,
}

#[derive(Debug, Clone)]
struct EventClassification {
    event_date: Option<String>,
    event_type: String,
    is_cash_obligation: bool,
    is_filing_obligation: bool,
    can_bank_reconcile: bool,
}

/// Reusable liabilities/reconciliation surface.
pub struct LiabilitiesService<'a> {
    client: &'a FreeAgentClient,
}

impl<'a> LiabilitiesService<'a> {
    /// Creates a new liabilities service.
    pub(crate) fn new(client: &'a FreeAgentClient) -> Self {
        Self { client }
    }

    /// Builds a merged tax calendar across company, payroll, and optional self-assessment inputs.
    pub async fn tax_calendar(&self, options: &TaxCalendarOptions) -> Result<TaxCalendar> {
        let personal = async {
            match options
                .user
                .as_deref()
                .filter(|user| !user.trim().is_empty())
            {
                Some(user) => self.self_assessment_items(user).await,
                None => Ok(Vec::new()),
            }
        };
        // Independent reads overlap, while merge order and errors stay deterministic.
        let (company, payroll, personal) = tokio::join!(
            self.company_calendar_items(),
            self.payroll_items(options.payroll_year),
            personal
        );
        let mut items = company?;
        items.extend(payroll?);
        items.extend(personal?);
        items.sort_by(calendar_entry_sort_key);
        Ok(TaxCalendar { items })
    }

    /// Reconciles likely HMRC-related bank payments against known tax liabilities.
    pub async fn reconcile_hmrc(&self, options: &ReconcileOptions) -> Result<ReconciliationReport> {
        let calendar = self
            .tax_calendar(&TaxCalendarOptions {
                user: options.user.clone(),
                payroll_year: options.payroll_year,
            })
            .await?;
        let payments = if calendar.items.iter().any(|item| item.can_bank_reconcile) {
            self.hmrc_payment_candidates().await?
        } else {
            Vec::new()
        };
        Ok(reconcile_calendar(
            calendar,
            &payments,
            options.match_window_days,
        ))
    }

    async fn company_calendar_items(&self) -> Result<Vec<TaxCalendarEntry>> {
        let value = self.client.get_json("company/tax_timeline", &[]).await?;
        Ok(flatten_value_items(&value)
            .into_iter()
            .map(|raw| {
                build_calendar_entry(
                    raw,
                    infer_tax_kind,
                    "company-tax",
                    "Company obligation",
                    "company.tax-timeline",
                    true,
                )
            })
            .collect())
    }

    async fn self_assessment_items(&self, user: &str) -> Result<Vec<TaxCalendarEntry>> {
        let value = self
            .client
            .list_paginated(
                &format!("users/{}/self_assessment_returns", user_id_segment(user)),
                "self_assessment_returns",
                &[],
                Pagination::all(),
            )
            .await?;

        let mut out = Vec::new();
        for raw in value.items {
            let payment_entries = self_assessment_payment_entries(&raw);
            if payment_entries.is_empty() {
                out.push(build_calendar_entry(
                    raw,
                    |_value, _fallback| "self-assessment".to_string(),
                    "self-assessment",
                    "Self Assessment",
                    "self-assessment-returns.list",
                    false,
                ));
            } else {
                out.extend(payment_entries);
            }
        }

        Ok(out)
    }

    async fn payroll_items(&self, payroll_year: Option<i32>) -> Result<Vec<TaxCalendarEntry>> {
        let year = payroll_year.unwrap_or_else(|| Utc::now().year());
        let value = self
            .client
            .get_json(&format!("payroll/{year}"), &[])
            .await?;

        Ok(flatten_value_items(&value)
            .into_iter()
            .map(|raw| {
                build_calendar_entry(
                    raw,
                    |_value, _fallback| "payroll".to_string(),
                    "payroll",
                    &format!("PAYE / Payroll {year}"),
                    "payroll.periods",
                    true,
                )
            })
            .collect())
    }

    async fn hmrc_payment_candidates(&self) -> Result<Vec<PaymentCandidate>> {
        let bank_accounts_spec = by_name("bank-accounts").ok_or_else(|| ChoSdkError::Config {
            message: "Missing bank-accounts resource spec".to_string(),
        })?;
        let bank_transactions_spec =
            by_name("bank-transactions").ok_or_else(|| ChoSdkError::Config {
                message: "Missing bank-transactions resource spec".to_string(),
            })?;

        let bank_accounts = self
            .client
            .resource(bank_accounts_spec)
            .list(&[], Pagination::all())
            .await?;
        let bank_transactions_api = self.client.resource(bank_transactions_spec);

        let mut out = Vec::new();
        for account in bank_accounts.items {
            let Some(bank_account_url) = infer_item_identifier(&account) else {
                continue;
            };

            let result = bank_transactions_api
                .list(
                    &[("bank_account".to_string(), bank_account_url.clone())],
                    Pagination::all(),
                )
                .await?;

            for item in result.items {
                if let Some(candidate) = payment_candidate_from_value(&item) {
                    out.push(candidate);
                }
            }
        }

        Ok(out)
    }
}

/// Adds status-trust fields to tax-like JSON values and returns the top-level trust summary.
pub fn annotate_tax_response(value: &mut Value) -> TaxStatusTrust {
    annotate_tax_value_recursive(value);
    build_tax_status_trust(value)
}

fn annotate_tax_value_recursive(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                annotate_tax_value_recursive(item);
            }
        }
        Value::Object(map) => {
            for child in map.values_mut() {
                annotate_tax_value_recursive(child);
            }

            if should_annotate_tax_object(map) {
                let trust = build_tax_status_trust(&Value::Object(map.clone()));
                insert_tax_status_trust(map, &trust);
            }
        }
        _ => {}
    }
}

fn build_tax_status_trust(value: &Value) -> TaxStatusTrust {
    let system_status = derive_system_status(value);
    let warning =
        Some("FreeAgent-reported status only; no bank reconciliation performed".to_string());

    TaxStatusTrust {
        system_status,
        status_source: "freeagent".to_string(),
        bank_reconciled: false,
        not_bank_reconciled: true,
        documentary_evidence: vec![],
        confidence: "low".to_string(),
        warning,
    }
}

fn insert_tax_status_trust(map: &mut Map<String, Value>, trust: &TaxStatusTrust) {
    map.insert(
        "system_status".to_string(),
        Value::String(trust.system_status.clone()),
    );
    map.insert(
        "status_source".to_string(),
        Value::String(trust.status_source.clone()),
    );
    map.insert(
        "bank_reconciled".to_string(),
        Value::Bool(trust.bank_reconciled),
    );
    map.insert(
        "not_bank_reconciled".to_string(),
        Value::Bool(trust.not_bank_reconciled),
    );
    map.insert(
        "documentary_evidence".to_string(),
        serde_json::to_value(&trust.documentary_evidence)
            .unwrap_or_else(|_| Value::Array(Vec::new())),
    );
    map.insert(
        "confidence".to_string(),
        Value::String(trust.confidence.clone()),
    );
    if let Some(warning) = &trust.warning {
        map.insert("status_warning".to_string(), Value::String(warning.clone()));
    }
}

fn should_annotate_tax_object(map: &Map<String, Value>) -> bool {
    [
        "status",
        "payment_status",
        "period_ends_on",
        "due_on",
        "payment_date",
        "deadline",
        "corporation_tax_return",
        "vat_return",
        "self_assessment_return",
        "payroll",
        "tax_type",
    ]
    .iter()
    .any(|key| map.contains_key(*key))
}

fn reconcile_calendar(
    calendar: TaxCalendar,
    payments: &[PaymentCandidate],
    match_window_days: i64,
) -> ReconciliationReport {
    // A single transfer must never clear two different liabilities. Count
    // every eligible pairing before selecting evidence for any item.
    let mut claims = HashMap::new();
    let candidates = calendar
        .items
        .iter()
        .map(|entry| {
            let hits = eligible_payments(entry, payments, match_window_days);
            for payment in &hits {
                if let Some(id) = payment.evidence.url.as_deref() {
                    *claims.entry(id).or_insert(0usize) += 1;
                }
            }
            hits
        })
        .collect::<Vec<_>>();

    let mut matched = 0;
    let mut unmatched = 0;
    let mut ambiguous = 0;
    let mut likely_stale = 0;
    let mut cannot_reconcile_with_current_data_source = 0;
    let mut not_a_payment_obligation = 0;
    let mut items = Vec::with_capacity(calendar.items.len());

    for (entry, hits) in calendar.items.into_iter().zip(candidates) {
        let mut item = reconcile_entry(entry, hits, &claims);
        if let Some(map) = item.obligation.raw.as_object_mut() {
            insert_tax_status_trust(map, &item.obligation.status_trust);
        }
        match item.reconciliation_status.as_str() {
            "matched" => matched += 1,
            "ambiguous" => ambiguous += 1,
            "likely_stale" => likely_stale += 1,
            "cannot_reconcile_with_current_data_source" => {
                cannot_reconcile_with_current_data_source += 1
            }
            "not_a_payment_obligation" => not_a_payment_obligation += 1,
            _ => unmatched += 1,
        }
        items.push(item);
    }

    ReconciliationReport {
        items,
        summary: ReconciliationSummary {
            matched,
            unmatched,
            ambiguous,
            likely_stale,
            cannot_reconcile_with_current_data_source,
            not_a_payment_obligation,
        },
    }
}

fn reconcile_entry(
    mut entry: TaxCalendarEntry,
    candidates: Vec<&PaymentCandidate>,
    claims: &HashMap<&str, usize>,
) -> ReconciliationItem {
    if entry.event_type != "payment_event" || !entry.is_cash_obligation {
        entry.status_trust.warning =
            Some("Not a payment obligation; excluded from HMRC bank reconciliation".to_string());
        return ReconciliationItem {
            obligation: entry,
            reconciliation_status: "not_a_payment_obligation".to_string(),
            related_candidates: vec![],
        };
    }

    if !entry.can_bank_reconcile {
        entry.status_trust.warning = Some(
            "Cannot reconcile with current data source; cho only has company-side bank evidence"
                .to_string(),
        );
        entry.status_trust.confidence = "low".to_string();
        return ReconciliationItem {
            obligation: entry,
            reconciliation_status: "cannot_reconcile_with_current_data_source".to_string(),
            related_candidates: vec![],
        };
    }

    let mut related = Vec::new();
    let reconciliation_status = if candidates.is_empty() {
        entry.status_trust.warning = Some(
            "No unique outgoing HMRC payment matched the amount, tax type and date window. Check HMRC before paying.".into()
        );
        "unmatched"
    } else if candidates.len() > 1
        || candidates[0]
            .evidence
            .url
            .as_deref()
            .and_then(|id| claims.get(id))
            != Some(&1)
    {
        related.extend(
            candidates
                .into_iter()
                .map(|payment| payment.evidence.clone()),
        );
        entry.status_trust.warning = Some(
            "Bank evidence is not unique. Check the HMRC allocation before treating this as paid."
                .into(),
        );
        "ambiguous"
    } else {
        let payment = candidates[0];
        let evidence = &payment.evidence;
        let stale = status_looks_unpaid(&entry.status_trust.system_status);
        entry.status_trust.status_source = "freeagent+bank_reconciliation".to_string();
        entry.status_trust.bank_reconciled = true;
        entry.status_trust.not_bank_reconciled = false;
        entry.status_trust.documentary_evidence = vec![evidence.clone()];
        entry.status_trust.confidence = if kind_matches_text(&entry.kind, &payment.normalized_text)
        {
            "high".to_string()
        } else {
            "medium".to_string()
        };
        entry.status_trust.warning = if stale {
            Some(
                "FreeAgent still reports unpaid/open, but a matching HMRC-like payment exists"
                    .to_string(),
            )
        } else {
            Some("Matched against HMRC-like bank activity".to_string())
        };

        if stale { "likely_stale" } else { "matched" }
    };

    ReconciliationItem {
        obligation: entry,
        reconciliation_status: reconciliation_status.to_string(),
        related_candidates: related,
    }
}

fn eligible_payments<'a>(
    entry: &TaxCalendarEntry,
    payments: &'a [PaymentCandidate],
    window: i64,
) -> Vec<&'a PaymentCandidate> {
    if !entry.can_bank_reconcile || !entry.is_cash_obligation || entry.event_type != "payment_event"
    {
        return Vec::new();
    }
    let Some(amount) = entry.amount.as_deref().and_then(pence).filter(|n| *n > 0) else {
        return Vec::new();
    };
    let Some(date) = entry.event_date.as_deref().and_then(parse_date_like) else {
        return Vec::new();
    };
    payments
        .iter()
        .filter(|payment| {
            payment.amount == Some(-amount)
                && payment
                    .dated_on
                    .is_some_and(|day| (day - date).num_days().abs() <= window)
                && !["corporation-tax", "vat", "self-assessment", "payroll"]
                    .iter()
                    .any(|kind| {
                        *kind != entry.kind && kind_matches_text(kind, &payment.normalized_text)
                    })
        })
        .collect()
}

fn kind_matches_text(kind: &str, text: &str) -> bool {
    match kind {
        "corporation-tax" => text.contains(" corporation tax ") || text.contains(" ct "),
        "vat" => text.contains(" vat "),
        "self-assessment" => text.contains(" self assessment ") || text.contains(" sa "),
        "payroll" => {
            text.contains(" paye ")
                || text.contains(" national insurance ")
                || text.contains(" ni ")
        }
        _ => false,
    }
}

fn payment_candidate_from_value(value: &Value) -> Option<PaymentCandidate> {
    let description = payment_description(value);
    let mut normalized_text = String::from(" ");
    for word in description
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        normalized_text.push_str(&word.to_ascii_lowercase());
        normalized_text.push(' ');
    }
    // VAT alone can be part of an ordinary merchant charge.
    if ![" hmrc ", " cumbernauld ", " shipley "]
        .iter()
        .any(|token| normalized_text.contains(token))
    {
        return None;
    }
    let amount = extract_first_string(value, &["amount", "value", "payment_value"]);
    let dated_on =
        extract_first_string(value, &["dated_on", "payment_date"]).map(normalize_date_like);
    Some(PaymentCandidate {
        amount: amount.as_deref().and_then(pence),
        dated_on: dated_on.as_deref().and_then(parse_date_like),
        normalized_text,
        evidence: DocumentaryEvidence {
            source: "bank-transaction".to_string(),
            url: infer_item_identifier(value).filter(|id| !id.trim().is_empty()),
            dated_on,
            amount,
            description: Some(description),
        },
    })
}

fn payment_description(value: &Value) -> String {
    let mut parts = Vec::new();

    for key in [
        "description",
        "raw_description",
        "bank_description",
        "original_description",
    ] {
        if let Some(value) = value.get(key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            parts.push(value.trim().to_string());
        }
    }

    if let Some(explanations) = value
        .get("bank_transaction_explanations")
        .and_then(Value::as_array)
    {
        for explanation in explanations {
            if let Some(value) = explanation.get("description").and_then(Value::as_str)
                && !value.trim().is_empty()
            {
                parts.push(value.trim().to_string());
            }
        }
    }

    parts.join(" ")
}

fn classify_event(
    raw: &Value,
    kind: &str,
    label: &str,
    period_ends_on: Option<&str>,
    due_on: Option<&str>,
    amount: Option<&str>,
    can_bank_reconcile: bool,
) -> EventClassification {
    let dated_on = extract_first_string(raw, &["dated_on", "date", "event_date"]);
    let payment_date = extract_first_string(raw, &["payment_date", "payable_on"]);
    let filing_deadline =
        extract_first_string(raw, &["filing_due_on", "deadline", "submission_due_on"]);
    let created_at = extract_first_string(raw, &["created_at"]);
    let nature = extract_first_string(raw, &["nature", "label"]).unwrap_or_default();
    let normalized = format!(
        "{} {} {} {}",
        kind,
        label,
        nature,
        extract_first_string(raw, &["description", "title", "name"]).unwrap_or_default()
    )
    .to_ascii_lowercase();

    let has_amount = amount.and_then(pence).is_some();
    let payroll_period_record =
        raw.get("frequency").is_some() && raw.get("period").is_some() && !has_amount;
    let refund_event =
        normalized.contains("refund due") || nature.to_ascii_lowercase().contains("refund");
    let filing_event = looks_like_filing_event(&normalized);
    let status_record = looks_like_status_record(&normalized);
    let cash_event = !refund_event
        && !filing_event
        && !payroll_period_record
        && ((normalized.contains("payment") || normalized.contains("paye"))
            || kind == "self-assessment"
            || (has_amount && (kind == "corporation-tax" || kind == "payroll"))
            || (has_amount && normalized.contains("tax due")));

    let event_type = if refund_event {
        "refund_event"
    } else if cash_event {
        "payment_event"
    } else if filing_event {
        "filing_event"
    } else if payroll_period_record || status_record {
        "status_record"
    } else if due_on.is_some() && has_amount {
        "payment_event"
    } else if due_on.is_some() {
        "filing_event"
    } else {
        "status_record"
    };

    let event_date = match event_type {
        "payment_event" => due_on
            .or(payment_date.as_deref())
            .or(dated_on.as_deref())
            .or(filing_deadline.as_deref())
            .map(normalize_date_like),
        "refund_event" => due_on
            .or(payment_date.as_deref())
            .or(dated_on.as_deref())
            .or(period_ends_on)
            .map(normalize_date_like),
        "filing_event" => due_on
            .or(filing_deadline.as_deref())
            .or(dated_on.as_deref())
            .or(period_ends_on)
            .map(normalize_date_like),
        _ => dated_on
            .as_deref()
            .or(period_ends_on)
            .or(due_on)
            .or(created_at.as_deref())
            .map(normalize_date_like),
    };

    EventClassification {
        event_date,
        event_type: event_type.to_string(),
        is_cash_obligation: event_type == "payment_event",
        is_filing_obligation: event_type == "filing_event",
        can_bank_reconcile: can_bank_reconcile && event_type == "payment_event",
    }
}

fn looks_like_filing_event(normalized: &str) -> bool {
    [
        "submission due",
        "submission",
        "submit",
        "filing",
        "file by",
        "filed by",
        "companies house",
        "return due",
        "return filed",
        "final accounts",
        "confirmation statement",
    ]
    .iter()
    .any(|token| normalized.contains(token))
}

fn looks_like_status_record(normalized: &str) -> bool {
    [
        "accounting period ending",
        "period ending",
        "year ending",
        "period end",
        "year end",
    ]
    .iter()
    .any(|token| normalized.contains(token))
}

fn calendar_entry_sort_key(
    left: &TaxCalendarEntry,
    right: &TaxCalendarEntry,
) -> std::cmp::Ordering {
    match (
        left.event_date.as_deref().and_then(parse_date_like),
        right.event_date.as_deref().and_then(parse_date_like),
    ) {
        (Some(left), Some(right)) => left.cmp(&right),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => left.label.cmp(&right.label),
    }
}

fn flatten_value_items(value: &Value) -> Vec<Value> {
    if let Some(items) = value.as_array() {
        return items.to_vec();
    }

    let Some(object) = value.as_object() else {
        return vec![value.clone()];
    };

    for preferred in [
        "items",
        "tax_timeline",
        "timeline",
        "events",
        "tax_events",
        "payroll",
        "periods",
        "periodic_payments",
    ] {
        if let Some(items) = object.get(preferred).and_then(Value::as_array) {
            return items.to_vec();
        }
    }

    let arrays = object
        .values()
        .filter_map(Value::as_array)
        .flat_map(|items| items.iter().cloned())
        .collect::<Vec<_>>();
    if !arrays.is_empty() {
        return arrays;
    }

    vec![value.clone()]
}

fn derive_system_status(value: &Value) -> String {
    for key in [
        "system_status",
        "status",
        "payment_status",
        "state",
        "filing_status",
    ] {
        if let Some(value) = value.get(key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return value.trim().to_string();
        }
    }

    for key in ["paid", "filed", "unpaid"] {
        if let Some(value) = value.get(key).and_then(Value::as_bool)
            && value
        {
            return key.to_string();
        }
    }

    "unknown".to_string()
}

fn infer_tax_kind(value: &Value, fallback: &str) -> String {
    let normalized = [
        extract_first_string(value, &["tax_type", "type", "kind"]),
        extract_first_string(value, &["nature"]),
        extract_first_string(value, &["description", "name", "title"]),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase();

    if normalized.contains("corporation") {
        "corporation-tax".to_string()
    } else if normalized.contains("vat") {
        "vat".to_string()
    } else if normalized.contains("self assessment") || normalized.contains("self-assessment") {
        "self-assessment".to_string()
    } else if normalized.contains("paye")
        || normalized.contains("payroll")
        || normalized.contains("national insurance")
        || normalized.contains("payslip")
        || normalized.contains("paye/ni")
    {
        "payroll".to_string()
    } else {
        fallback.to_string()
    }
}

fn derive_label(value: &Value, fallback: &str) -> String {
    for key in ["title", "description", "name", "tax_type", "type"] {
        if let Some(value) = value.get(key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return value.trim().to_string();
        }
    }

    fallback.to_string()
}

fn extract_due_date(value: &Value) -> Option<String> {
    extract_first_string(
        value,
        &[
            "due_on",
            "due_date",
            "payment_date",
            "deadline",
            "payable_on",
            "next_payment_date",
        ],
    )
    .map(normalize_date_like)
}

fn extract_first_string(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        match value.get(*key) {
            Some(Value::String(raw)) if !raw.trim().is_empty() => return Some(raw.clone()),
            Some(Value::Number(raw)) => return Some(raw.to_string()),
            _ => {}
        }
    }
    None
}

fn extract_amount_string(value: &Value) -> Option<String> {
    for key in [
        "amount_due",
        "amount",
        "value",
        "total_value",
        "gross_value",
        "payment_value",
        "outstanding_value",
        "balance",
    ] {
        match value.get(key) {
            Some(Value::String(raw)) if !raw.trim().is_empty() => return Some(raw.clone()),
            Some(Value::Number(raw)) => return Some(raw.to_string()),
            _ => {}
        }
    }
    None
}

fn infer_item_identifier(value: &Value) -> Option<String> {
    if let Some(url) = value.get("url").and_then(Value::as_str) {
        return Some(url.to_string());
    }

    if let Some(id) = value.get("id").and_then(Value::as_str) {
        return Some(id.to_string());
    }

    value
        .get("id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string())
}

/// Signed exact pence for bank matching. Never round sub-penny amounts.
fn pence(value: &str) -> Option<i64> {
    let raw = value.trim().strip_prefix('£').unwrap_or(value.trim());
    let (sign, raw) = raw.strip_prefix('-').map_or((1, raw), |n| (-1, n));
    let raw = raw.strip_prefix('£').unwrap_or(raw);
    let (units, decimals) = raw.split_once('.').unwrap_or((raw, ""));
    let mut groups = units.split(',');
    let major = groups.next()?;
    if major.is_empty()
        || (units.contains(',') && major.len() > 3)
        || !major.bytes().all(|b| b.is_ascii_digit())
        || groups.any(|group| group.len() != 3 || !group.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let minor = match decimals.as_bytes() {
        [] => 0,
        [a] if a.is_ascii_digit() => (a - b'0') * 10,
        [a, b] if a.is_ascii_digit() && b.is_ascii_digit() => (a - b'0') * 10 + (b - b'0'),
        _ => return None,
    };
    let total = units
        .replace(',', "")
        .parse::<i64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(i64::from(minor))?;
    Some(total * sign)
}

fn parse_date_like(value: &str) -> Option<NaiveDate> {
    let normalized = normalize_date_like(value);
    NaiveDate::parse_from_str(&normalized, "%Y-%m-%d").ok()
}

fn normalize_date_like(value: impl AsRef<str>) -> String {
    value.as_ref().chars().take(10).collect()
}

fn status_looks_unpaid(status: &str) -> bool {
    let normalized = status.to_ascii_lowercase();
    ["unpaid", "open", "overdue", "draft", "due", "pending"]
        .iter()
        .any(|token| normalized.contains(token))
}

fn user_id_segment(user: &str) -> String {
    let trimmed = user.trim().trim_end_matches('/');
    if (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
        && let Some(id) = trimmed.rsplit('/').next()
    {
        return url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
    }

    url::form_urlencoded::byte_serialize(trimmed.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn due() -> TaxCalendarEntry {
        build_calendar_entry(
            json!({"description":"Corporation Tax due","due_on":"2026-01-31","amount_due":"100.00","status":"unpaid"}),
            infer_tax_kind,
            "company-tax",
            "Tax",
            "company.tax-timeline",
            true,
        )
    }

    fn transfer(id: &str, description: &str, amount: &str, date: &str) -> PaymentCandidate {
        payment_candidate_from_value(
            &json!({"url":id,"description":description,"amount":amount,"dated_on":date}),
        )
        .unwrap()
    }

    #[test]
    fn bank_matches_require_an_exact_debit_in_window_and_no_tax_conflict() {
        for payment in [
            transfer("a", "HMRC Self Assessment", "-100.00", "2026-01-30"),
            transfer("b", "HMRC VAT", "-100.00", "2026-01-30"),
            transfer("c", "HMRC Corporation Tax", "-100.01", "2026-01-30"),
            transfer("d", "HMRC", "100.00", "2026-01-30"),
            transfer("e", "HMRC", "-100.00", "2025-01-30"),
            transfer("f", "HMRC", "-100.00", ""),
            transfer("g", "HMRC", "", "2026-01-30"),
        ] {
            let report = reconcile_calendar(TaxCalendar { items: vec![due()] }, &[payment], 45);
            assert_eq!(report.summary.unmatched, 1);
            assert!(!report.items[0].obligation.status_trust.bank_reconciled);
        }
        assert!(
            payment_candidate_from_value(&json!({"description":"Private coffee VAT"})).is_none()
        );
    }

    #[test]
    fn ambiguous_debits_are_visible_and_cannot_clear_multiple_obligations() {
        let payment = transfer("a", "HMRC", "-100.00", "2026-01-30");
        let report = reconcile_calendar(
            TaxCalendar {
                items: vec![due(), due()],
            },
            std::slice::from_ref(&payment),
            45,
        );
        assert_eq!(report.summary.ambiguous, 2);
        assert!(
            report
                .items
                .iter()
                .all(|item| !item.obligation.status_trust.bank_reconciled
                    && item.related_candidates.len() == 1)
        );
        let report = reconcile_calendar(
            TaxCalendar { items: vec![due()] },
            &[payment, transfer("b", "HMRC", "-100.00", "2026-01-30")],
            45,
        );
        assert_eq!(report.summary.ambiguous, 1);
        assert_eq!(report.items[0].related_candidates.len(), 2);
    }

    #[test]
    fn precise_pence_rejects_malformed_subpenny_or_overflow_amounts() {
        assert_eq!(pence("-£10,015.69"), Some(-1_001_569));
        assert_eq!(pence("10.2"), Some(1020));
        for invalid in ["10,01.55", "1.001", "nan", "-999999999999999999999", "$300"] {
            assert_eq!(pence(invalid), None);
        }
    }
}
