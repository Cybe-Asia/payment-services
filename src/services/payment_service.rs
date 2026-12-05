use crate::utils::error::ServiceError;
use std::sync::Arc;

use chrono::{Duration, Utc};
use neo4rs::{Graph, Query};
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use uuid::Uuid;

use crate::clients::doku::{CreateCheckoutRequest as DokuCheckoutRequest, DokuClient, DokuWebhook};
use crate::clients::xendit::{CreateInvoiceRequest as XenditInvoiceReq, XenditClient};
use crate::models::payment::Payment;
use crate::models::payment_proof::PaymentProof;
use crate::repositories::payment_repository::{
    CreateProofInput, ManualBankDetails, PaymentReviewDetail, PaymentReviewRow,
};
use crate::repositories::payment_settings_repository::{
    ManualBankAccount, PaymentSettings, PaymentSettingsSeed, UpdatePaymentSettings,
};
use crate::repositories::{
    fee_obligation_repository, fee_structure_repository, payment_repository,
    payment_settings_repository,
    promotion_repository::{self, PromotionRuleSnapshot},
};

pub use payment_repository::PaymentReviewFilters;

#[derive(Debug)]
pub struct CreateInvoiceOutcome {
    pub payment_id: String,
    pub hosted_invoice_url: String,
    pub amount: i64,
    pub gross_amount: i64,
    pub discount_amount: i64,
    pub net_amount: i64,
    pub promotion_code: Option<String>,
    pub promotion_rule_id: Option<String>,
    pub line_items: Vec<PaymentLineItem>,
    pub currency: String,
    pub expires_at: String,
}

#[derive(Debug, serde::Serialize)]
pub struct ManualPaymentOutcome {
    pub payment: Payment,
    pub settings: PaymentSettings,
}

#[derive(Debug, serde::Serialize)]
pub struct PaymentReviewList {
    pub rows: Vec<PaymentReviewRow>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Clone)]
pub struct PaymentNotificationContext {
    pub parent_name: String,
    pub email: String,
    pub whatsapp: String,
    pub school: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct NotificationChannelPreference {
    event: String,
    channels: Vec<String>,
}

pub const NOTIFICATION_CHANNEL_EMAIL: &str = "email";
pub const NOTIFICATION_CHANNEL_WHATSAPP: &str = "whatsapp";

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewManualPaymentRequest {
    pub decision: String,
    pub verified_amount: Option<i64>,
    pub note: Option<String>,
}

pub struct PaymentContext<'a> {
    pub graph: Arc<Graph>,
    pub xendit: &'a XenditClient,
    pub tenant_id: &'a str,
    pub default_due_hours: i64,
    pub settings_seed: PaymentSettingsSeed,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcceptedPricingSnapshot {
    snapshot_version: String,
    currency: String,
    amount_due_now: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DokuCheckoutOutcome {
    pub payment_id: String,
    pub checkout_url: String,
    pub amount: i64,
    pub currency: String,
    pub pricing_snapshot_hash: String,
    pub provider: &'static str,
}

pub async fn create_doku_checkout(
    graph: &Graph,
    doku: &DokuClient,
    tenant_id: &str,
    offer_id: &str,
    owned_lead_ids: &[String],
    attempt: u32,
    seed: &PaymentSettingsSeed,
) -> Result<DokuCheckoutOutcome, ServiceError> {
    if !(1..=5).contains(&attempt) {
        return Err("attempt must be between 1 and 5".into());
    }
    let (offer, pricing) =
        accepted_offer_pricing(graph, tenant_id, offer_id, owned_lead_ids).await?;
    if offer.auto_generated {
        return Err("This offer uses its configured automatic bank invoice".into());
    }
    let settings = get_payment_settings(graph, seed).await?;
    if !settings.doku_enabled {
        return Err("DOKU offer payment is disabled by the school".into());
    }
    if pricing.amount_due_now <= 0 || pricing.currency != "IDR" {
        return Err("accepted snapshot has no payable DOKU due-now obligation".into());
    }

    let idempotency_material = format!(
        "doku:{}:{}:{}:{}",
        offer.offer_id, offer.offer_revision, offer.pricing_snapshot_hash, attempt
    );
    let idempotency_hash = hex::encode(Sha256::digest(idempotency_material.as_bytes()));
    let payment_id = format!("PAY-DOKU-{}", &idempotency_hash[..24]);
    if let Some(existing) = payment_repository::find_by_id(graph, &payment_id)
        .await
        .map_err(ServiceError::failed("existing DOKU payment lookup failed"))?
    {
        if existing.payment_method.as_deref() != Some("doku")
            || existing.amount != pricing.amount_due_now
            || existing.currency != pricing.currency
        {
            return Err("existing DOKU payment does not match accepted snapshot".into());
        }
        if matches!(existing.status.as_str(), "expired" | "failed" | "cancelled") {
            return Err("DOKU payment attempt is terminal; retry with the next attempt".into());
        }
        if existing.status == "paid" {
            return Err("accepted offer due-now payment is already paid".into());
        }
        if let Some(url) = existing.hosted_invoice_url {
            return Ok(DokuCheckoutOutcome {
                payment_id,
                checkout_url: url,
                amount: existing.amount,
                currency: existing.currency,
                pricing_snapshot_hash: offer.pricing_snapshot_hash,
                provider: "doku",
            });
        }
    }
    let request_id = format!("DS{}", &idempotency_hash[..48]);
    let invoice_number = format!("DS{}", &idempotency_hash[..24]);
    let reserved = payment_repository::reserve_offer_payment_slot(
        graph,
        tenant_id,
        &offer,
        &payment_id,
        "doku",
        true,
    )
    .await
    .map_err(ServiceError::failed("DOKU payment reservation failed"))?;
    if !reserved {
        return Err(
            "another offer payment method is already active for this accepted snapshot".into(),
        );
    }
    let response = doku
        .create_checkout(&DokuCheckoutRequest {
            request_id: &request_id,
            invoice_number: &invoice_number,
            amount: pricing.amount_due_now,
            currency: &pricing.currency,
            due_minutes: 60 * 24,
            return_url: None,
        })
        .await?;
    let persisted = payment_repository::upsert_doku_pending(
        graph,
        &payment_id,
        tenant_id,
        &offer,
        pricing.amount_due_now,
        &pricing.currency,
        &invoice_number,
        &response.request_id,
        attempt,
        &response.checkout_url,
        &response.token_id,
        response.session_id.as_deref(),
    )
    .await
    .map_err(ServiceError::failed("DOKU payment persistence failed"))?;
    if !persisted {
        return Err(
            "another offer payment method is already active for this accepted snapshot".into(),
        );
    }
    Ok(DokuCheckoutOutcome {
        payment_id,
        checkout_url: response.checkout_url,
        amount: pricing.amount_due_now,
        currency: pricing.currency,
        pricing_snapshot_hash: offer.pricing_snapshot_hash,
        provider: "doku",
    })
}

async fn accepted_offer_pricing(
    graph: &Graph,
    tenant_id: &str,
    offer_id: &str,
    owned_lead_ids: &[String],
) -> Result<
    (
        payment_repository::AcceptedOfferSnapshot,
        AcceptedPricingSnapshot,
    ),
    ServiceError,
> {
    let offer = payment_repository::find_accepted_offer_snapshot(
        graph,
        offer_id,
        owned_lead_ids,
        tenant_id,
    )
    .await
    .map_err(ServiceError::failed("accepted offer lookup failed"))?
    .ok_or_else(|| "accepted offer snapshot not found for current parent".to_string())?;
    let actual_hash = hex::encode(Sha256::digest(offer.pricing_snapshot_json.as_bytes()));
    if actual_hash != offer.pricing_snapshot_hash {
        return Err("accepted pricing snapshot integrity check failed".into());
    }
    let pricing: AcceptedPricingSnapshot = serde_json::from_str(&offer.pricing_snapshot_json)
        .map_err(|_| "accepted pricing snapshot is malformed".to_string())?;
    if pricing.snapshot_version != "offer-pricing-v1" {
        return Err("accepted pricing snapshot version is unsupported".into());
    }
    Ok((offer, pricing))
}

pub async fn offer_manual_payment_settings(
    graph: &Graph,
    tenant_id: &str,
    offer_id: &str,
    owned_lead_ids: &[String],
    seed: &PaymentSettingsSeed,
) -> Result<PaymentSettings, ServiceError> {
    let (offer, _) = accepted_offer_pricing(graph, tenant_id, offer_id, owned_lead_ids).await?;
    let mut settings = get_payment_settings(graph, seed).await?;
    settings.xendit_enabled = false;
    if !settings.manual_transfer_enabled && !settings.qris_enabled {
        return Err("manual offer payment is disabled".into());
    }
    restrict_to_offer_bank_account(settings, &offer)
}

pub async fn offer_payment_settings(
    graph: &Graph,
    tenant_id: &str,
    offer_id: &str,
    owned_lead_ids: &[String],
    seed: &PaymentSettingsSeed,
) -> Result<PaymentSettings, ServiceError> {
    let (offer, _) = accepted_offer_pricing(graph, tenant_id, offer_id, owned_lead_ids).await?;
    let mut settings = get_payment_settings(graph, seed).await?;
    settings.xendit_enabled = false;
    restrict_to_offer_bank_account(settings, &offer)
}

/// Automatic offers are bound to the capital-levy bank account captured at
/// issue time, so the parent may only see (and pay to) that destination;
/// online checkout and QRIS are rejected for these offers, so hide them too.
fn restrict_to_offer_bank_account(
    mut settings: PaymentSettings,
    offer: &payment_repository::AcceptedOfferSnapshot,
) -> Result<PaymentSettings, ServiceError> {
    if !offer.auto_generated {
        return Ok(settings);
    }
    if offer.bank_account_id.is_empty() {
        return Err("Automatic offer bank account is missing".into());
    }
    let manual_transfer_enabled = settings.manual_transfer_enabled;
    settings.manual_bank_accounts.retain(|account| {
        manual_transfer_enabled && account.enabled && account.id == offer.bank_account_id
    });
    if settings.manual_bank_accounts.is_empty() {
        return Err("Automatic offer bank account is not configured".into());
    }
    settings.qris_enabled = false;
    settings.doku_enabled = false;
    Ok(settings)
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PayableOffer {
    pub offer_id: String,
    pub student_name: String,
    pub amount_due_now: i64,
    pub currency: String,
    pub payment_id: Option<String>,
    pub payment_status: Option<String>,
}

/// Enrolment (offer due-now) obligations staff can record a desk payment
/// for: offers the parent already accepted and that are not paid yet.
pub async fn list_payable_offers(
    graph: &Graph,
    tenant_id: &str,
    lead_id: &str,
) -> Result<Vec<PayableOffer>, ServiceError> {
    let rows = payment_repository::list_accepted_unpaid_offers(graph, lead_id, tenant_id)
        .await
        .map_err(ServiceError::failed("payable offers lookup failed"))?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(offer_id, student_name, pricing, payment_id, payment_status)| {
                let pricing: AcceptedPricingSnapshot = serde_json::from_str(&pricing).ok()?;
                (pricing.amount_due_now > 0).then_some(PayableOffer {
                    offer_id,
                    student_name,
                    amount_due_now: pricing.amount_due_now,
                    currency: pricing.currency,
                    payment_id,
                    payment_status,
                })
            },
        )
        .collect())
}

pub async fn create_offer_manual_payment(
    graph: &Graph,
    tenant_id: &str,
    offer_id: &str,
    owned_lead_ids: &[String],
    manual_bank_account_id: Option<&str>,
    default_due_hours: i64,
    seed: &PaymentSettingsSeed,
) -> Result<ManualPaymentOutcome, ServiceError> {
    let (offer, pricing) =
        accepted_offer_pricing(graph, tenant_id, offer_id, owned_lead_ids).await?;
    if pricing.amount_due_now <= 0 || pricing.currency != "IDR" {
        return Err("accepted snapshot has no payable manual due-now obligation".into());
    }

    let mut settings = get_payment_settings(graph, seed).await?;
    settings.xendit_enabled = false;
    if !settings.manual_transfer_enabled && !settings.qris_enabled {
        return Err("manual offer payment is disabled".into());
    }

    let idempotency_material = format!(
        "manual:{}:{}:{}",
        offer.offer_id, offer.offer_revision, offer.pricing_snapshot_hash
    );
    let idempotency_hash = hex::encode(Sha256::digest(idempotency_material.as_bytes()));
    let payment_id = format!("PAY-MANUAL-{}", &idempotency_hash[..24]);
    if let Some(existing) = payment_repository::find_by_id(graph, &payment_id)
        .await
        .map_err(ServiceError::failed(
            "existing manual offer payment lookup failed",
        ))?
    {
        if existing.payment_method.as_deref() != Some("manual_transfer")
            || existing.amount != pricing.amount_due_now
            || existing.currency != pricing.currency
        {
            return Err("existing manual offer payment does not match accepted snapshot".into());
        }
        if matches!(existing.status.as_str(), "expired" | "failed" | "cancelled") {
            return Err(
                "manual offer payment is terminal; an authorized replacement is required".into(),
            );
        }
        return Ok(ManualPaymentOutcome {
            payment: existing,
            settings,
        });
    }

    let manual_bank_account_id = if offer.auto_generated {
        if offer.bank_account_id.is_empty() {
            return Err("Automatic offer bank account is missing".into());
        }
        if manual_bank_account_id.is_some_and(|id| id != offer.bank_account_id) {
            return Err("Bank account does not match this offer".into());
        }
        Some(offer.bank_account_id.as_str())
    } else {
        manual_bank_account_id
    };
    let bank = resolve_manual_bank_details(&settings, manual_bank_account_id)?;
    let due_at = Utc::now() + Duration::hours(default_due_hours.max(1));
    let manual_reference = format!("OFFER-{}", &idempotency_hash[..10].to_uppercase());
    let reserved = payment_repository::reserve_offer_payment_slot(
        graph,
        tenant_id,
        &offer,
        &payment_id,
        "manual_transfer",
        false,
    )
    .await
    .map_err(ServiceError::failed(
        "manual offer payment reservation failed",
    ))?;
    if !reserved {
        return Err(
            "another offer payment method is already active for this accepted snapshot".into(),
        );
    }
    let persisted = payment_repository::upsert_offer_manual_pending(
        graph,
        &payment_id,
        tenant_id,
        &offer,
        pricing.amount_due_now,
        &pricing.currency,
        &due_at.to_rfc3339(),
        &manual_reference,
        &bank,
    )
    .await
    .map_err(ServiceError::failed(
        "manual offer payment persistence failed",
    ))?;
    if !persisted {
        return Err(
            "another offer payment method is already active for this accepted snapshot".into(),
        );
    }
    let payment = payment_repository::find_by_id(graph, &payment_id)
        .await
        .map_err(ServiceError::failed("manual offer payment fetch failed"))?
        .ok_or_else(|| "manual offer payment was not returned".to_string())?;
    Ok(ManualPaymentOutcome { payment, settings })
}

pub async fn handle_doku_webhook(
    graph: &Graph,
    request_id: &str,
    webhook: &DokuWebhook,
) -> Result<bool, ServiceError> {
    let payment = payment_repository::find_by_invoice_ref(graph, &webhook.order.invoice_number)
        .await
        .map_err(ServiceError::failed("DOKU payment lookup failed"))?
        .ok_or_else(|| "DOKU payment reference not found".to_string())?;
    let expected_request_id = payment_repository::find_doku_request_id(graph, &payment.payment_id)
        .await
        .map_err(ServiceError::failed("DOKU request reference lookup failed"))?
        .ok_or_else(|| "DOKU original request reference is missing".to_string())?;
    validate_doku_callback_contract(
        payment.amount,
        &payment.currency,
        payment.payment_method.as_deref(),
        &expected_request_id,
        webhook,
    )?;
    let raw_status = webhook
        .transaction
        .as_ref()
        .map(|value| value.status.as_str())
        .or(webhook.order.status.as_deref())
        .unwrap_or("PENDING")
        .to_ascii_uppercase();
    let status = match raw_status.as_str() {
        "SUCCESS" | "PAID" | "SETTLED" => "paid",
        "EXPIRED" | "ORDER_EXPIRED" => "expired",
        "FAILED" => "failed",
        "CANCELLED" => "cancelled",
        _ => "pending",
    };
    let provider_reference = webhook
        .transaction
        .as_ref()
        .and_then(|value| value.original_request_id.as_deref());
    let applied = payment_repository::apply_doku_webhook(
        graph,
        request_id,
        &payment.payment_id,
        status,
        provider_reference,
    )
    .await
    .map_err(ServiceError::failed("DOKU webhook persistence failed"))?;
    if applied && status == "paid" {
        let persisted = payment_repository::find_by_id(graph, &payment.payment_id)
            .await
            .map_err(ServiceError::failed(
                "DOKU payment state confirmation failed",
            ))?
            .ok_or_else(|| "DOKU payment disappeared after callback persistence".to_string())?;
        if should_apply_doku_paid_side_effect(applied, status, &persisted.status) {
            apply_paid_side_effects(graph, &persisted).await?;
        }
    }
    Ok(applied)
}

fn should_apply_doku_paid_side_effect(
    callback_applied: bool,
    callback_status: &str,
    persisted_status: &str,
) -> bool {
    callback_applied && callback_status == "paid" && persisted_status == "paid"
}

/// Finance-only recovery path for a missing or delayed webhook. The same
/// amount/currency/provider checks and idempotent persistence used by the
/// webhook path are deliberately reused here; a browser return can never
/// call this function directly.
pub async fn reconcile_doku_payment(
    graph: &Graph,
    doku: &DokuClient,
    tenant_id: &str,
    payment_id: &str,
) -> Result<Payment, ServiceError> {
    let payment = payment_repository::find_by_id(graph, payment_id)
        .await
        .map_err(ServiceError::failed("DOKU payment lookup failed"))?
        .ok_or_else(|| "DOKU payment not found".to_string())?;
    if payment.tenant_id != tenant_id || payment.payment_method.as_deref() != Some("doku") {
        return Err("DOKU payment not found for current tenant".into());
    }
    if payment.status == "paid" {
        return Ok(payment);
    }
    let invoice_number = payment
        .invoice_ref
        .as_deref()
        .ok_or_else(|| "DOKU invoice reference is missing".to_string())?;
    let request_id = format!("DS-RECON-{}", Uuid::new_v4().simple());
    let provider_status = doku.check_status(invoice_number, &request_id).await?;
    if provider_status.order.invoice_number != invoice_number {
        return Err("DOKU reconciliation reference mismatch".into());
    }
    handle_doku_webhook(graph, &request_id, &provider_status).await?;
    payment_repository::find_by_id(graph, payment_id)
        .await
        .map_err(ServiceError::failed(
            "reconciled DOKU payment lookup failed",
        ))?
        .ok_or_else(|| "reconciled DOKU payment was not found".into())
}

fn validate_doku_callback_contract(
    expected_amount: i64,
    expected_currency: &str,
    expected_provider: Option<&str>,
    expected_request_id: &str,
    webhook: &DokuWebhook,
) -> Result<(), ServiceError> {
    let amount = webhook
        .order
        .amount
        .as_i64()
        .or_else(|| {
            webhook.order.amount.as_f64().and_then(|value| {
                (value.is_finite()
                    && value.fract() == 0.0
                    && value >= 0.0
                    && value <= i64::MAX as f64)
                    .then_some(value as i64)
            })
        })
        .ok_or_else(|| "DOKU callback amount must be an integer".to_string())?;
    let provider_request_id = webhook
        .transaction
        .as_ref()
        .and_then(|transaction| transaction.original_request_id.as_deref());
    if expected_amount != amount
        || expected_currency != webhook.order.currency
        || expected_provider != Some("doku")
        || provider_request_id != Some(expected_request_id)
    {
        return Err("DOKU callback amount, currency, provider, or reference mismatch".into());
    }
    Ok(())
}

const STATIC_QRIS_ACCOUNT_ID: &str = "__qris";

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentLineItem {
    pub label: String,
    pub amount: i64,
}

#[derive(Debug, Clone)]
struct PaymentCalculation {
    gross_amount: i64,
    discount_amount: i64,
    net_amount: i64,
    promotion_code: Option<String>,
    promotion_rule_id: Option<String>,
    promotion_snapshot_json: Option<String>,
    line_items_json: String,
    line_items: Vec<PaymentLineItem>,
}

async fn calculate_payment(
    graph: &Graph,
    lead_id: &str,
    school_code: &str,
    payment_type: &str,
    unit_amount: i64,
    _currency: &str,
    student_count: i64,
) -> Result<PaymentCalculation, ServiceError> {
    let gross_amount = unit_amount.saturating_mul(student_count).max(0);
    // Every promotion that applies to this charge right now, the Lead's
    // verified discount code included. Eligibility is evaluated here, when
    // the invoice is computed; a payment that already exists keeps the
    // amounts it was created with.
    let candidates = promotion_repository::find_candidates_for_lead(graph, lead_id, payment_type)
        .await
        .map_err(ServiceError::failed("promotion lookup failed"))?;
    let rule = select_promotion(gross_amount, candidates);
    let discount_amount = rule
        .as_ref()
        .map(|rule| calculate_discount_amount(gross_amount, rule))
        .unwrap_or(0);
    let net_amount = (gross_amount - discount_amount).max(0);

    let mut line_items = vec![PaymentLineItem {
        label: format!("{} — {}", pretty_payment_type(payment_type), school_code),
        amount: gross_amount,
    }];
    if let Some(rule) = &rule {
        if discount_amount > 0 {
            let label_prefix = match rule.source.as_str() {
                promotion_repository::SOURCE_LEAD_PROMOTION_CODE => "Promotion discount",
                promotion_repository::SOURCE_GLOBAL_LADDER => "Early-bird discount",
                promotion_repository::SOURCE_DISCOUNT_CODE => "Discount code",
                _ => "Reference code discount",
            };
            line_items.push(PaymentLineItem {
                label: format!("{} ({})", label_prefix, rule.promotion_code),
                amount: -discount_amount,
            });
        }
    }
    let line_items_json = serde_json::to_string(&line_items)
        .map_err(ServiceError::failed("line item encode failed"))?;
    let promotion_snapshot_json = rule.as_ref().map(|rule| {
        serde_json::json!({
            "promotionCode": rule.promotion_code,
            "promotionRuleId": rule.promotion_rule_id,
            "promotionSource": rule.source,
            "discountType": rule.discount_type,
            "discountValue": rule.discount_value,
            "maxDiscountAmount": rule.max_discount_amount,
            "minNetAmount": rule.min_net_amount,
        })
        .to_string()
    });

    Ok(PaymentCalculation {
        gross_amount,
        discount_amount,
        net_amount,
        promotion_code: rule.as_ref().map(|rule| rule.promotion_code.clone()),
        promotion_rule_id: rule.as_ref().map(|rule| rule.promotion_rule_id.clone()),
        promotion_snapshot_json,
        line_items_json,
        line_items,
    })
}

/// One payment, one promotion: promotions never stack. Every candidate is
/// ranked by the rupiah it actually takes off THIS gross and the largest
/// reduction wins, so a family with both a reference-code promotion and a
/// discount code gets the better of the two, never both. On a tie the more
/// specific source is the one recorded: a promotion staff attached to the
/// Lead, then the family's discount code, then the global ladder, then the
/// reference code. A candidate that takes nothing off is not recorded.
fn select_promotion(
    gross_amount: i64,
    candidates: Vec<PromotionRuleSnapshot>,
) -> Option<PromotionRuleSnapshot> {
    candidates
        .into_iter()
        .map(|rule| (calculate_discount_amount(gross_amount, &rule), rule))
        .filter(|(discount, _)| *discount > 0)
        .max_by_key(|(discount, rule)| {
            let priority = match rule.source.as_str() {
                promotion_repository::SOURCE_LEAD_PROMOTION_CODE => 3i64,
                promotion_repository::SOURCE_DISCOUNT_CODE => 2,
                promotion_repository::SOURCE_GLOBAL_LADDER => 1,
                _ => 0,
            };
            (*discount, priority)
        })
        .map(|(_, rule)| rule)
}

/// Rupiah a rule takes off `gross_amount`. Amounts are whole rupiah (IDR
/// has no minor unit here), integer arithmetic only.
///
/// - `percent`: the value is capped at 100 and the result is rounded down
///   to the rupiah (`gross × percent ÷ 100`, integer division), so a
///   rounding difference of less than one rupiah stays on the invoice.
/// - `fixed_amount`: the value itself, once per invoice.
/// - Then the rule's own cap (`max_discount_amount`) and floor
///   (`min_net_amount`) apply, and the discount never exceeds the gross:
///   the total cannot go below zero.
fn calculate_discount_amount(gross_amount: i64, rule: &PromotionRuleSnapshot) -> i64 {
    if gross_amount <= 0 {
        return 0;
    }
    let raw_discount = match rule.discount_type.as_str() {
        "fixed_amount" => rule.discount_value,
        "percent" => gross_amount
            .saturating_mul(rule.discount_value.clamp(0, 100))
            .saturating_div(100),
        _ => 0,
    }
    .max(0);
    let capped = rule
        .max_discount_amount
        .map(|cap| raw_discount.min(cap.max(0)))
        .unwrap_or(raw_discount);
    let min_net = rule.min_net_amount.unwrap_or(0).max(0);
    let max_allowed_discount = (gross_amount - min_net).max(0);
    capped.min(max_allowed_discount)
}

pub async fn create_invoice(
    ctx: PaymentContext<'_>,
    admission_id: &str,
    payment_type: &str,
) -> Result<CreateInvoiceOutcome, ServiceError> {
    let settings = get_payment_settings(&ctx.graph, &ctx.settings_seed).await?;
    if !settings.xendit_enabled {
        return Err("xendit payment method is disabled".into());
    }

    // 1) Look up the Lead (parent contact info + school selection).
    let lead = fetch_lead(&ctx.graph, admission_id, ctx.tenant_id)
        .await?
        .ok_or_else(|| "Lead not found".to_string())?;

    // 2) Resolve school_id from the lead's target_school_preference (code).
    let school_id = crate::repositories::school_repository::find_school_id_by_code(
        &ctx.graph,
        ctx.tenant_id,
        &lead.target_school_preference,
    )
    .await
    .map_err(ServiceError::failed("school lookup failed"))?
    .ok_or_else(|| {
        format!(
            "school not found for code {}",
            lead.target_school_preference
        )
    })?;

    // 3) Look up active FeeStructure to get the *per-student* amount.
    let fs =
        fee_structure_repository::find_active(&ctx.graph, ctx.tenant_id, &school_id, payment_type)
            .await
            .map_err(ServiceError::failed("fee structure lookup failed"))?
            .ok_or_else(|| {
                format!(
                    "no active FeeStructure for {} / {}",
                    school_id, payment_type
                )
            })?;

    // 3b) Count the students this Lead-level payment covers (see payable_student_count).
    let student_count = payable_student_count(&ctx.graph, &lead.lead_id, payment_type).await?;
    if student_count == 0 {
        return Err(
            "no students registered for this application — add at least one student before paying"
                .into(),
        );
    }
    let calculation = calculate_payment(
        &ctx.graph,
        &lead.lead_id,
        &fs.school_code,
        payment_type,
        fs.amount,
        &fs.currency,
        student_count,
    )
    .await?;

    // 4) Create (or reuse pending) FeeObligation with the *scaled* total.
    let due_at = Utc::now() + Duration::hours(ctx.default_due_hours);
    let due_iso = due_at.to_rfc3339();
    let obligation_id = format!("FEEOBL-{}", Uuid::new_v4());
    let obligation = fee_obligation_repository::upsert_for_lead(
        &ctx.graph,
        fee_obligation_repository::FeeObligationUpsert {
            tenant_id: ctx.tenant_id,
            lead_id: &lead.lead_id,
            obligation_type: payment_type,
            amount_due: calculation.net_amount,
            currency: &fs.currency,
            due_iso: &due_iso,
            new_id: &obligation_id,
            gross_amount: calculation.gross_amount,
            discount_amount: calculation.discount_amount,
            promotion_code: calculation.promotion_code.as_deref(),
            promotion_rule_id: calculation.promotion_rule_id.as_deref(),
            promotion_snapshot_json: calculation.promotion_snapshot_json.as_deref(),
            line_items_json: &calculation.line_items_json,
        },
    )
    .await
    .map_err(ServiceError::failed("fee obligation upsert failed"))?;

    let payment_id = format!("PAY-{}", Uuid::new_v4());

    // 5) Create Xendit invoice with the scaled total.
    let description = format!(
        "{} — {} × {} student{}",
        pretty_payment_type(payment_type),
        fs.school_code,
        student_count,
        if student_count == 1 { "" } else { "s" },
    );
    let xendit_req = XenditInvoiceReq {
        external_id: &payment_id,
        amount: calculation.net_amount,
        currency: &fs.currency,
        description: &description,
        payer_email: &lead.email,
        customer_name: &lead.parent_name,
        customer_phone: &lead.whatsapp,
        invoice_duration_seconds: ctx.default_due_hours * 3600,
    };
    let invoice = ctx.xendit.create_invoice(&xendit_req).await?;

    // 6) Persist Payment node linked to Lead and FeeObligation.
    payment_repository::create_pending(
        &ctx.graph,
        &payment_id,
        ctx.tenant_id,
        payment_type,
        calculation.net_amount,
        &fs.currency,
        &invoice.id,
        &invoice.id,
        &invoice.invoice_url,
        &invoice
            .expiry_date
            .clone()
            .unwrap_or_else(|| due_at.to_rfc3339()),
        &obligation.fee_obligation_id,
        &lead.lead_id,
        calculation.gross_amount,
        calculation.discount_amount,
        calculation.promotion_code.as_deref(),
        calculation.promotion_rule_id.as_deref(),
        calculation.promotion_snapshot_json.as_deref(),
        &calculation.line_items_json,
    )
    .await
    .map_err(ServiceError::failed("payment persist failed"))?;

    // 7) Advance the Application lifecycle `submitted → payment_pending`
    //    (best-effort — the Application node is owned by admission-service
    //    but we share the neo4j, so a direct cypher is simpler than an
    //    HTTP hop. If the Application doesn't exist yet, the UPDATE just
    //    matches zero rows.)
    set_application_status_for_lead(&ctx.graph, &lead.lead_id, "submitted", "payment_pending")
        .await;

    info!(
        payment_id=%payment_id,
        admission_id=%admission_id,
        unit_amount=fs.amount,
        student_count=student_count,
        gross_amount=calculation.gross_amount,
        discount_amount=calculation.discount_amount,
        net_amount=calculation.net_amount,
        currency=%fs.currency,
        "created pending payment + xendit invoice"
    );

    Ok(CreateInvoiceOutcome {
        payment_id,
        hosted_invoice_url: invoice.invoice_url,
        amount: calculation.net_amount,
        gross_amount: calculation.gross_amount,
        discount_amount: calculation.discount_amount,
        net_amount: calculation.net_amount,
        promotion_code: calculation.promotion_code,
        promotion_rule_id: calculation.promotion_rule_id,
        line_items: calculation.line_items,
        currency: fs.currency,
        expires_at: invoice.expiry_date.unwrap_or_else(|| due_at.to_rfc3339()),
    })
}

pub async fn create_manual_payment(
    ctx: PaymentContext<'_>,
    admission_id: &str,
    payment_type: &str,
    manual_bank_account_id: Option<&str>,
) -> Result<ManualPaymentOutcome, ServiceError> {
    let settings = get_payment_settings(&ctx.graph, &ctx.settings_seed).await?;
    if !settings.manual_transfer_enabled && !settings.qris_enabled {
        return Err("proof-based payment methods are disabled".into());
    }

    let lead = fetch_lead(&ctx.graph, admission_id, ctx.tenant_id)
        .await?
        .ok_or_else(|| "Lead not found".to_string())?;

    if let Some(existing) = payment_repository::find_active_manual_for_lead(
        &ctx.graph,
        &lead.lead_id,
        ctx.tenant_id,
        payment_type,
    )
    .await
    .map_err(ServiceError::failed("manual payment lookup failed"))?
    {
        if let Some(selected_id) = manual_bank_account_id {
            if can_update_manual_destination(&existing) {
                let bank = resolve_manual_bank_details(&settings, Some(selected_id))?;
                if should_update_manual_destination(&existing, &bank) {
                    payment_repository::update_manual_bank_details(
                        &ctx.graph,
                        &existing.payment_id,
                        &bank,
                    )
                    .await
                    .map_err(ServiceError::failed("manual payment bank update failed"))?;

                    let updated = payment_repository::find_by_id(&ctx.graph, &existing.payment_id)
                        .await
                        .map_err(ServiceError::failed("manual payment fetch failed"))?
                        .ok_or_else(|| "manual payment updated but not found".to_string())?;

                    return Ok(ManualPaymentOutcome {
                        payment: updated,
                        settings,
                    });
                }
            }
        }

        return Ok(ManualPaymentOutcome {
            payment: existing,
            settings,
        });
    }

    let school_id = crate::repositories::school_repository::find_school_id_by_code(
        &ctx.graph,
        ctx.tenant_id,
        &lead.target_school_preference,
    )
    .await
    .map_err(ServiceError::failed("school lookup failed"))?
    .ok_or_else(|| {
        format!(
            "school not found for code {}",
            lead.target_school_preference
        )
    })?;

    let fs =
        fee_structure_repository::find_active(&ctx.graph, ctx.tenant_id, &school_id, payment_type)
            .await
            .map_err(ServiceError::failed("fee structure lookup failed"))?
            .ok_or_else(|| {
                format!(
                    "no active FeeStructure for {} / {}",
                    school_id, payment_type
                )
            })?;

    let student_count = payable_student_count(&ctx.graph, &lead.lead_id, payment_type).await?;
    if student_count == 0 {
        return Err(
            "no students registered for this application — add at least one student before paying"
                .into(),
        );
    }
    let calculation = calculate_payment(
        &ctx.graph,
        &lead.lead_id,
        &fs.school_code,
        payment_type,
        fs.amount,
        &fs.currency,
        student_count,
    )
    .await?;

    let due_at = Utc::now() + Duration::hours(ctx.default_due_hours);
    let due_iso = due_at.to_rfc3339();
    let obligation_id = format!("FEEOBL-{}", Uuid::new_v4());
    let obligation = fee_obligation_repository::upsert_for_lead(
        &ctx.graph,
        fee_obligation_repository::FeeObligationUpsert {
            tenant_id: ctx.tenant_id,
            lead_id: &lead.lead_id,
            obligation_type: payment_type,
            amount_due: calculation.net_amount,
            currency: &fs.currency,
            due_iso: &due_iso,
            new_id: &obligation_id,
            gross_amount: calculation.gross_amount,
            discount_amount: calculation.discount_amount,
            promotion_code: calculation.promotion_code.as_deref(),
            promotion_rule_id: calculation.promotion_rule_id.as_deref(),
            promotion_snapshot_json: calculation.promotion_snapshot_json.as_deref(),
            line_items_json: &calculation.line_items_json,
        },
    )
    .await
    .map_err(ServiceError::failed("fee obligation upsert failed"))?;

    let payment_id = format!("PAY-{}", Uuid::new_v4());
    let manual_reference = format!("TWSI-{}", &payment_id.trim_start_matches("PAY-")[..8]);
    let bank = resolve_manual_bank_details(&settings, manual_bank_account_id)?;

    payment_repository::create_manual_pending(
        &ctx.graph,
        &payment_id,
        ctx.tenant_id,
        payment_type,
        calculation.net_amount,
        &fs.currency,
        &due_at.to_rfc3339(),
        &obligation.fee_obligation_id,
        &lead.lead_id,
        &manual_reference,
        &bank,
        calculation.gross_amount,
        calculation.discount_amount,
        calculation.promotion_code.as_deref(),
        calculation.promotion_rule_id.as_deref(),
        calculation.promotion_snapshot_json.as_deref(),
        &calculation.line_items_json,
    )
    .await
    .map_err(ServiceError::failed("manual payment persist failed"))?;

    set_application_status_for_lead(&ctx.graph, &lead.lead_id, "submitted", "payment_pending")
        .await;

    let payment = payment_repository::find_by_id(&ctx.graph, &payment_id)
        .await
        .map_err(ServiceError::failed("manual payment fetch failed"))?
        .ok_or_else(|| "manual payment created but not found".to_string())?;

    Ok(ManualPaymentOutcome { payment, settings })
}

/// Preview what this Lead would be charged without actually creating an
/// invoice. Powers the frontend's payment page breakdown:
/// "Rp 1.000.000 × 2 students = Rp 2.000.000".
pub async fn preview_invoice(
    graph: &Graph,
    tenant_id: &str,
    admission_id: &str,
    payment_type: &str,
) -> Result<InvoicePreview, ServiceError> {
    let lead = fetch_lead(graph, admission_id, tenant_id)
        .await?
        .ok_or_else(|| "Lead not found".to_string())?;

    let school_id = crate::repositories::school_repository::find_school_id_by_code(
        graph,
        tenant_id,
        &lead.target_school_preference,
    )
    .await
    .map_err(ServiceError::failed("school lookup failed"))?
    .ok_or_else(|| {
        format!(
            "school not found for code {}",
            lead.target_school_preference
        )
    })?;

    let fs = fee_structure_repository::find_active(graph, tenant_id, &school_id, payment_type)
        .await
        .map_err(ServiceError::failed("fee structure lookup failed"))?
        .ok_or_else(|| {
            format!(
                "no active FeeStructure for {} / {}",
                school_id, payment_type
            )
        })?;

    // Same count as create_invoice and create_manual_payment.
    let student_count = payable_student_count(graph, &lead.lead_id, payment_type).await?;
    let calculation = calculate_payment(
        graph,
        &lead.lead_id,
        &fs.school_code,
        payment_type,
        fs.amount,
        &fs.currency,
        student_count,
    )
    .await?;

    Ok(InvoicePreview {
        school_code: fs.school_code,
        payment_type: payment_type.to_string(),
        unit_amount: fs.amount,
        currency: fs.currency,
        student_count,
        total: calculation.net_amount,
        gross_amount: calculation.gross_amount,
        discount_amount: calculation.discount_amount,
        net_amount: calculation.net_amount,
        promotion_code: calculation.promotion_code,
        promotion_rule_id: calculation.promotion_rule_id,
        line_items: calculation.line_items,
    })
}

pub async fn get_payment_settings(
    graph: &Graph,
    seed: &PaymentSettingsSeed,
) -> Result<PaymentSettings, ServiceError> {
    payment_settings_repository::get_or_seed(graph, seed)
        .await
        .map_err(ServiceError::failed("payment settings fetch failed"))
}

pub async fn update_payment_settings(
    graph: &Graph,
    seed: &PaymentSettingsSeed,
    payload: UpdatePaymentSettings,
    actor: &str,
) -> Result<PaymentSettings, ServiceError> {
    let current = get_payment_settings(graph, seed).await?;
    let merged = merge_payment_settings(current, payload);
    payment_settings_repository::update(graph, &seed.tenant_id, merged, actor)
        .await
        .map_err(ServiceError::failed("payment settings update failed"))
}

/// The settings a save writes: the payload over the current values (fields it leaves out keep theirs).
pub fn merge_payment_settings(
    current: PaymentSettings,
    payload: UpdatePaymentSettings,
) -> UpdatePaymentSettings {
    UpdatePaymentSettings {
        xendit_enabled: false,
        doku_enabled: payload.doku_enabled,
        manual_transfer_enabled: payload.manual_transfer_enabled,
        qris_enabled: Some(payload.qris_enabled.unwrap_or(current.qris_enabled)),
        qris_image_url: Some(payload.qris_image_url.unwrap_or(current.qris_image_url)),
        qris_label: Some(payload.qris_label.unwrap_or(current.qris_label)),
        qris_instructions: Some(
            payload
                .qris_instructions
                .unwrap_or(current.qris_instructions),
        ),
        bank_name: Some(payload.bank_name.unwrap_or(current.bank_name)),
        bank_account_name: Some(
            payload
                .bank_account_name
                .unwrap_or(current.bank_account_name),
        ),
        bank_account_number: Some(
            payload
                .bank_account_number
                .unwrap_or(current.bank_account_number),
        ),
        instructions: Some(payload.instructions.unwrap_or(current.instructions)),
        manual_bank_accounts: Some(
            payload
                .manual_bank_accounts
                .unwrap_or(current.manual_bank_accounts),
        ),
    }
}

fn resolve_manual_bank_details(
    settings: &PaymentSettings,
    selected_id: Option<&str>,
) -> Result<ManualBankDetails, ServiceError> {
    let selected_id = selected_id.map(str::trim).filter(|id| !id.is_empty());
    if selected_id == Some(STATIC_QRIS_ACCOUNT_ID) {
        return resolve_qris_details(settings);
    }

    let enabled_accounts: Vec<&ManualBankAccount> = if settings.manual_transfer_enabled {
        settings
            .manual_bank_accounts
            .iter()
            .filter(|account| account.enabled)
            .collect()
    } else {
        Vec::new()
    };

    let account = if let Some(selected_id) = selected_id {
        enabled_accounts
            .iter()
            .copied()
            .find(|account| account.id == selected_id)
            .ok_or_else(|| "selected manual bank account is not available".to_string())?
    } else if let Some(account) = enabled_accounts.first().copied() {
        account
    } else if settings.manual_transfer_enabled {
        if settings.bank_name.trim().is_empty()
            && settings.bank_account_name.trim().is_empty()
            && settings.bank_account_number.trim().is_empty()
        {
            return Err("manual transfer destination bank account is not configured".into());
        }
        return Ok(ManualBankDetails {
            bank_account_id: String::new(),
            bank_name: settings.bank_name.clone(),
            account_name: settings.bank_account_name.clone(),
            account_number: settings.bank_account_number.clone(),
            instructions: settings.instructions.clone(),
        });
    } else if settings.qris_enabled {
        return resolve_qris_details(settings);
    } else {
        return Err("proof-based payment destination is not configured".into());
    };

    Ok(ManualBankDetails {
        bank_account_id: account.id.clone(),
        bank_name: account.bank_name.clone(),
        account_name: account.account_name.clone(),
        account_number: account.account_number.clone(),
        instructions: if account.instructions.is_empty() {
            settings.instructions.clone()
        } else {
            account.instructions.clone()
        },
    })
}

fn resolve_qris_details(settings: &PaymentSettings) -> Result<ManualBankDetails, ServiceError> {
    if !settings.qris_enabled || settings.qris_image_url.trim().is_empty() {
        return Err("QRIS payment method is not configured".into());
    }

    Ok(ManualBankDetails {
        bank_account_id: STATIC_QRIS_ACCOUNT_ID.to_string(),
        bank_name: if settings.qris_label.trim().is_empty() {
            "QRIS".to_string()
        } else {
            settings.qris_label.clone()
        },
        account_name: "Static QRIS".to_string(),
        account_number: String::new(),
        instructions: settings.qris_instructions.clone(),
    })
}

fn can_update_manual_destination(payment: &Payment) -> bool {
    matches!(
        payment.status.as_str(),
        "awaiting_proof" | "underpaid" | "proof_rejected"
    )
}

fn should_update_manual_destination(payment: &Payment, bank: &ManualBankDetails) -> bool {
    payment
        .manual_bank_account_id
        .as_deref()
        .unwrap_or_default()
        != bank.bank_account_id
        || payment
            .bank_name
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        || payment
            .bank_account_name
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        || payment
            .bank_account_number
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
}

pub async fn record_manual_proof(
    graph: &Graph,
    input: CreateProofInput<'_>,
) -> Result<PaymentProof, ServiceError> {
    let proof = payment_repository::create_payment_proof(graph, input)
        .await
        .map_err(ServiceError::failed("payment proof persist failed"))?;
    if proof.payment_proof_id.is_empty() {
        return Err("payment no longer accepts transfer proof".into());
    }
    Ok(proof)
}

pub async fn list_manual_review_rows(
    graph: &Graph,
    tenant_id: &str,
    filters: PaymentReviewFilters<'_>,
    limit: i64,
    offset: i64,
) -> Result<PaymentReviewList, ServiceError> {
    let rows = payment_repository::list_review_rows(graph, tenant_id, filters, limit, offset)
        .await
        .map_err(ServiceError::failed("payment review queue failed"))?;
    let total = payment_repository::count_review_rows(graph, tenant_id, filters)
        .await
        .map_err(ServiceError::failed("payment review count failed"))?;
    Ok(PaymentReviewList {
        rows,
        total,
        limit,
        offset,
    })
}

pub async fn get_manual_review_detail(
    graph: &Graph,
    tenant_id: &str,
    payment_id: &str,
) -> Result<Option<PaymentReviewDetail>, ServiceError> {
    payment_repository::find_review_detail(graph, tenant_id, payment_id)
        .await
        .map_err(ServiceError::failed("payment review detail failed"))
}

/// Returned when the reviewer uploaded the evidence they are reviewing.
pub const SEGREGATION_OF_DUTIES: &str =
    "segregation of duties: you uploaded this payment's proof, another approver must review it";

pub async fn review_manual_payment(
    graph: &Graph,
    tenant_id: &str,
    payment_id: &str,
    payload: ReviewManualPaymentRequest,
    actor: &str,
) -> Result<Payment, ServiceError> {
    let payment = payment_repository::find_by_id(graph, payment_id)
        .await
        .map_err(ServiceError::failed("payment fetch failed"))?
        .ok_or_else(|| "Payment not found".to_string())?;

    if payment.tenant_id != tenant_id {
        return Err("Payment not found".into());
    }

    if payment.payment_method.as_deref() != Some("manual_transfer") {
        return Err("payment is not a manual transfer".into());
    }
    if !payment_repository::manual_review_allowed(&payment.status) {
        return Err("payment is not waiting for finance review".into());
    }
    if payment_repository::actor_uploaded_live_proof(graph, payment_id, actor)
        .await
        .map_err(ServiceError::failed("proof lookup failed"))?
    {
        return Err(SEGREGATION_OF_DUTIES.into());
    }

    let due = payment.amount.max(0);
    let current_verified = payment.amount_verified.unwrap_or(0).max(0);
    let submitted = payment.amount_submitted.unwrap_or(0).max(current_verified);
    let note = payload.note.clone().unwrap_or_default();
    let decision = payload.decision.to_lowercase();

    let (payment_status, proof_status, verified, short, overpaid, rejection_reason, receipt_ref) =
        match decision.as_str() {
            "approve" => {
                let verified = payload
                    .verified_amount
                    .unwrap_or(submitted)
                    .max(current_verified);
                if verified < due {
                    return Err("verified amount is lower than amount due; use underpaid".into());
                }
                (
                    "paid",
                    "approved",
                    verified,
                    0,
                    (verified - due).max(0),
                    "",
                    Some(payment_id),
                )
            }
            "underpaid" => {
                let verified = payload
                    .verified_amount
                    .ok_or_else(|| "verifiedAmount is required for underpaid review".to_string())?;
                if verified <= 0 {
                    return Err("verifiedAmount must be greater than zero".into());
                }
                if verified >= due {
                    return Err("verifiedAmount covers the full amount; use approve".into());
                }
                (
                    "underpaid",
                    "approved",
                    verified,
                    due - verified,
                    0,
                    "",
                    None,
                )
            }
            "reject" => {
                if note.trim().is_empty() {
                    return Err("review note is required when rejecting proof".into());
                }
                let short = (due - current_verified).max(0);
                let status = if current_verified > 0 {
                    "underpaid"
                } else {
                    "proof_rejected"
                };
                (
                    status,
                    "rejected",
                    current_verified,
                    short,
                    0,
                    note.as_str(),
                    None,
                )
            }
            _ => return Err("decision must be approve, underpaid, or reject".into()),
        };

    let applied = payment_repository::review_manual_payment(
        graph,
        payment_repository::ManualPaymentReviewUpdate {
            payment_id,
            tenant_id,
            payment_status,
            proof_status,
            amount_verified: verified,
            short_amount: short,
            overpaid_amount: overpaid,
            note: if note.trim().is_empty() {
                None
            } else {
                Some(note.as_str())
            },
            rejection_reason: if rejection_reason.is_empty() {
                None
            } else {
                Some(rejection_reason)
            },
            reviewed_by: actor,
            receipt_ref,
        },
    )
    .await
    .map_err(ServiceError::failed("payment review persist failed"))?;
    if !applied {
        return Err("payment review conflicted with another terminal transition".into());
    }

    let reviewed = payment_repository::find_by_id(graph, payment_id)
        .await
        .map_err(ServiceError::failed("payment fetch after review failed"))?
        .ok_or_else(|| "Payment not found after review".to_string())?;

    if reviewed.status == "paid" {
        apply_paid_side_effects(graph, &reviewed).await?;
    }

    Ok(reviewed)
}

#[derive(Debug, serde::Serialize)]
pub struct InvoicePreview {
    #[serde(rename = "schoolCode")]
    pub school_code: String,
    #[serde(rename = "paymentType")]
    pub payment_type: String,
    /// Fee per student, as published by the school's FeeStructure.
    #[serde(rename = "unitAmount")]
    pub unit_amount: i64,
    pub currency: String,
    #[serde(rename = "studentCount")]
    pub student_count: i64,
    /// Net due amount. Kept for backwards-compatible frontend readers.
    pub total: i64,
    #[serde(rename = "grossAmount")]
    pub gross_amount: i64,
    #[serde(rename = "discountAmount")]
    pub discount_amount: i64,
    #[serde(rename = "netAmount")]
    pub net_amount: i64,
    #[serde(rename = "promotionCode", skip_serializing_if = "Option::is_none")]
    pub promotion_code: Option<String>,
    #[serde(rename = "promotionRuleId", skip_serializing_if = "Option::is_none")]
    pub promotion_rule_id: Option<String>,
    #[serde(rename = "lineItems")]
    pub line_items: Vec<PaymentLineItem>,
}

/// Conditionally advance `Application.status` for the Application bound
/// to this Lead. Matches only if the current status is `from_status`
/// (idempotent — a double-fire from Xendit webhook + poll doesn't
/// re-transition). Best-effort: if there's no Application yet (first
/// invoice created before students were submitted, or non-standard
/// flow) the query just matches zero rows and we move on.
///
/// Owned by admission-service, but we do this via direct cypher since
/// the graph is shared and it avoids a synchronous HTTP dependency.
async fn set_application_status_for_lead(
    graph: &Graph,
    lead_id: &str,
    from_status: &str,
    to_status: &str,
) {
    let q = Query::new(
        "MATCH (l:Lead {lead_id:$lead_id})-[:CONVERTED_TO]->(a:Application) \
         WHERE a.status = $from \
         SET a.status = $to, a.updated_at = datetime() \
         RETURN a.application_id AS id"
            .to_string(),
    )
    .param("lead_id", lead_id.to_string())
    .param("from", from_status.to_string())
    .param("to", to_status.to_string());

    match graph.execute(q).await {
        Ok(mut res) => {
            // Drain so the transaction commits. Don't care about the row.
            let _ = res.next().await;
            info!(lead_id=%lead_id, from=%from_status, to=%to_status, "application status advanced (best-effort)");
        }
        Err(e) => {
            warn!(lead_id=%lead_id, error=%e, "failed to advance application status; payment flow continues");
        }
    }
}

/// Cascade every ApplicantStudent under a Lead from `submitted` to
/// `test_pending` once the application fee is paid. Per spec §4.4,
/// passing the fee is what gates access to the entrance test.
///
/// The cypher is idempotent and no-op for students that are already
/// past `submitted` (e.g. an admin-advanced student, or a re-payment).
/// When an enrolment_fee Payment is confirmed paid, advance every
/// ApplicantStudent under the Lead that's in `offer_accepted` all the
/// way to `handed_to_sis`, creating the EnrolledStudent node and the
/// (ApplicantStudent)-[:ENROLLED_AS]->(EnrolledStudent) edge per
/// spec §2.2 (admissions + SIS linked, not overwritten).
///
/// student_id is `STU-<uuid>` and student_number is `{SCHOOL}{YEAR}-<4hex>`.
/// For MVP we compute both inline in cypher using randomUUID() +
/// current-year toString — good enough until SIS gets its own service
/// with a real sequencing store.
///
/// Idempotent via MERGE; if the kid is already enrolled the query
/// no-ops.
async fn cascade_students_on_enrolment_paid(graph: &Graph, lead_id: &str) {
    let q = Query::new([ENROLMENT_READY_STUDENTS, " \
         WITH s, o, randomUUID() AS uid, toString(date().year) AS yyyy \
         MERGE (e:EnrolledStudent {applicant_student_id: s.studentId}) \
         ON CREATE SET e.student_id = 'STU-' + uid, \
                       e.student_number = coalesce(replace(o.target_school_id, 'SCH-', ''), 'DS') + yyyy + '-' + toUpper(substring(uid, 0, 4)), \
                       e.tenant_id = o.tenant_id, \
                       e.school_id = coalesce(o.target_school_id, ''), \
                       e.year_group = coalesce(o.target_year_group, ''), \
                       e.status = 'active', \
                       e.enrolment_date = toString(date()), \
                       e.created_at = datetime(), e.updated_at = datetime() \
         ON MATCH SET e.updated_at = datetime() \
         MERGE (s)-[:ENROLLED_AS]->(e) \
         SET s.applicantStatus = 'handed_to_sis', s.updatedAt = datetime() \
         RETURN count(s) AS enrolled_count"]
        .concat())
    .param("lead_id", lead_id.to_string());
    match graph.execute(q).await {
        Ok(mut res) => {
            let _ = res.next().await;
            info!(lead_id=%lead_id, "students cascaded → handed_to_sis (EnrolledStudent created)");
        }
        Err(e) => {
            warn!(lead_id=%lead_id, error=%e, "failed to enrol students on enrolment_paid");
        }
    }
}

/// Unlocks the entrance test only for the children the paid invoice priced:
/// the fee counts the Lead's children when the Payment is created, so a
/// child added later is not covered by it.
async fn cascade_students_to_test_pending(graph: &Graph, lead_id: &str, payment_id: &str) {
    let q = Query::new(
        "MATCH (p:Payment {payment_id:$payment_id}) \
         MATCH (:Lead {lead_id:$lead_id})-[:HAS_STUDENT]->(s:Student) \
         WHERE coalesce(s.applicantStatus, 'submitted') = 'submitted' \
           AND coalesce(s.createdAt, p.created_at) <= p.created_at \
         SET s.applicantStatus = 'test_pending', s.updatedAt = datetime()"
            .to_string(),
    )
    .param("lead_id", lead_id.to_string())
    .param("payment_id", payment_id.to_string());
    if let Err(e) = graph.run(q).await {
        warn!(lead_id=%lead_id, error=%e, "failed to cascade students to test_pending");
    } else {
        info!(lead_id=%lead_id, "students cascaded → test_pending");
    }
}

/// Lead children `cascade_students_on_enrolment_paid` enrols (binds `s` and `o`).
const ENROLMENT_READY_STUDENTS: &str =
    "MATCH (:Lead {lead_id: $lead_id})-[:HAS_STUDENT]->(s:Student) \
     MATCH (s)-[:HAS_OFFER]->(o:Offer)-[:ACCEPTED_VIA]->(a:OfferAcceptance) \
     WHERE coalesce(s.applicantStatus, '') IN ['documents_verified','offer_accepted'] \
       AND o.status='accepted' AND a.status='accepted' \
       AND EXISTS { MATCH (s)-[:REQUIRES_DOCUMENT]->(:DocumentRequest {request_type:'application_document_pack',status:'approved'}) }";

/// How many students a Lead-level payment is priced for. Payments live on the
/// resolved Lead and approval cascades over its children, so the count comes from
/// the Lead and the payment type only, never from the id the caller sent (bug hunt
/// PAY-1: a child's `STU-` id used to price N children as one).
/// shortcut: enrolment_fee counts children ready now; one who becomes ready before
/// approval is also enrolled. Upgrade to a per-student payment if that fee returns.
async fn payable_student_count(
    graph: &Graph,
    lead_id: &str,
    payment_type: &str,
) -> Result<i64, ServiceError> {
    let cypher = if payment_type == "enrolment_fee" {
        format!("{ENROLMENT_READY_STUDENTS} RETURN count(DISTINCT s) AS n")
    } else {
        "MATCH (:Lead {lead_id:$lead_id})-[:HAS_STUDENT]->(s:Student) RETURN count(s) AS n"
            .to_string()
    };
    let q = Query::new(cypher).param("lead_id", lead_id.to_string());
    let mut result = graph
        .execute(q)
        .await
        .map_err(ServiceError::failed("student count"))?;
    if let Some(row) = result
        .next()
        .await
        .map_err(ServiceError::failed("student count row"))?
    {
        Ok(row.get::<i64>("n").unwrap_or(0))
    } else {
        Ok(0)
    }
}

pub async fn fetch_payment(
    graph: &Graph,
    payment_id: &str,
) -> Result<Option<Payment>, ServiceError> {
    payment_repository::find_by_id(graph, payment_id)
        .await
        .map_err(ServiceError::failed("payment fetch failed"))
}

pub async fn payment_notification_context(
    graph: &Graph,
    payment: &Payment,
) -> Result<Option<PaymentNotificationContext>, ServiceError> {
    let Some(lead_id) = payment.lead_id.as_deref() else {
        return Ok(None);
    };
    let Some(lead) = fetch_lead(graph, lead_id, &payment.tenant_id).await? else {
        return Ok(None);
    };
    Ok(Some(PaymentNotificationContext {
        parent_name: lead.parent_name,
        email: lead.email,
        whatsapp: lead.whatsapp,
        school: lead.target_school_preference,
    }))
}

pub async fn resolve_notification_channels(
    graph: &Graph,
    school_code: &str,
    event: &str,
) -> Result<Vec<String>, ServiceError> {
    let key = school_code
        .trim()
        .trim_start_matches("SCH-")
        .trim_start_matches("sch-")
        .to_uppercase();
    if key.is_empty() {
        return Ok(default_notification_channels_for_event(event));
    }
    let q = Query::new(
        "MATCH (s:AdmissionsSettings) \
         WHERE toUpper(s.school_id) = $key \
            OR toUpper(s.school_id) = 'SCH-' + $key \
         RETURN s.notification_channels_json AS channelsJson \
         ORDER BY s.academic_year DESC, s.updated_at DESC \
         LIMIT 1"
            .to_string(),
    )
    .param("key", key);
    let mut result = graph
        .execute(q)
        .await
        .map_err(ServiceError::failed("notification channels fetch"))?;
    if let Some(row) = result
        .next()
        .await
        .map_err(ServiceError::failed("notification channels row"))?
    {
        let channels_json = row.get::<String>("channelsJson").unwrap_or_default();
        let preferences = parse_notification_channels(&channels_json);
        return Ok(channels_for_event(&preferences, event));
    }
    Ok(default_notification_channels_for_event(event))
}

pub async fn mark_payment_notification_queued(
    graph: &Graph,
    payment_id: &str,
    event: &str,
    channel: &str,
) -> Result<bool, ServiceError> {
    let property = match (event, channel) {
        ("payment_approved", "email") => "payment_approved_email_queued_at",
        ("payment_approved", "whatsapp") => "payment_approved_whatsapp_queued_at",
        ("payment_underpaid", "email") => "payment_underpaid_email_queued_at",
        ("payment_underpaid", "whatsapp") => "payment_underpaid_whatsapp_queued_at",
        ("payment_rejected", "email") => "payment_rejected_email_queued_at",
        ("payment_rejected", "whatsapp") => "payment_rejected_whatsapp_queued_at",
        _ => {
            return Err(format!(
                "unsupported payment notification event/channel: {event}/{channel}"
            )
            .into())
        }
    };
    let now = Utc::now().to_rfc3339();
    let cypher = format!(
        "MATCH (p:Payment {{payment_id: $payment_id}}) \
         WHERE p.{property} IS NULL \
         SET p.{property} = datetime($now) \
         RETURN true AS marked"
    );
    let q = Query::new(cypher)
        .param("payment_id", payment_id.to_string())
        .param("now", now);
    let mut result = graph
        .execute(q)
        .await
        .map_err(ServiceError::failed("mark payment notification"))?;
    Ok(result
        .next()
        .await
        .map_err(ServiceError::failed("mark payment notification row"))?
        .is_some())
}

fn default_notification_channels_for_event(_event: &str) -> Vec<String> {
    vec![NOTIFICATION_CHANNEL_EMAIL.to_string()]
}

fn parse_notification_channels(value: &str) -> Vec<NotificationChannelPreference> {
    serde_json::from_str::<Vec<NotificationChannelPreference>>(value).unwrap_or_default()
}

fn channels_for_event(preferences: &[NotificationChannelPreference], event: &str) -> Vec<String> {
    let mut channels = preferences
        .iter()
        .find(|preference| preference.event == event)
        .map(|preference| normalize_notification_channels(&preference.channels))
        .unwrap_or_default();
    if channels.is_empty() {
        channels.push(NOTIFICATION_CHANNEL_EMAIL.to_string());
    }
    channels
}

fn normalize_notification_channels(channels: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for channel in channels {
        let canonical = match channel.trim().to_ascii_lowercase().as_str() {
            "email" | "mail" => NOTIFICATION_CHANNEL_EMAIL,
            "whatsapp" | "wa" | "phone" => NOTIFICATION_CHANNEL_WHATSAPP,
            _ => continue,
        };
        if !out.iter().any(|value| value == canonical) {
            out.push(canonical.to_string());
        }
    }
    out
}

/// Refresh a pending payment by asking Xendit for the authoritative status.
///
/// Why: In dev/test/staging our webhook URL isn't publicly reachable, so
/// Xendit can't call us when the invoice is paid. The frontend polls this
/// endpoint instead; on each poll we ask Xendit for the truth and persist.
///
/// No-op when the local status is already terminal (paid/expired/failed) or
/// when we have no Xendit invoice id to query.
pub async fn fetch_payment_refreshed(
    graph: &Graph,
    xendit: &XenditClient,
    payment_id: &str,
) -> Result<Option<Payment>, ServiceError> {
    let Some(current) = fetch_payment(graph, payment_id).await? else {
        return Ok(None);
    };

    if current.status != "pending" {
        return Ok(Some(current));
    }
    // Browser polling is deliberately non-authoritative for DOKU. Only a
    // verified webhook (or a future authenticated reconciliation command)
    // may change its status; never query the legacy Xendit API for it.
    if current.payment_method.as_deref() == Some("doku") {
        return Ok(Some(current));
    }
    let Some(invoice_id) = current.invoice_ref.clone() else {
        return Ok(Some(current));
    };
    if invoice_id.is_empty() {
        return Ok(Some(current));
    }

    match xendit.get_invoice(&invoice_id).await {
        Ok(fresh) => {
            let upstream = fresh.status.to_uppercase();
            match upstream.as_str() {
                "PAID" | "SETTLED" => {
                    let marked = payment_repository::mark_paid(
                        graph,
                        payment_id,
                        fresh
                            .payment_method
                            .as_deref()
                            .or(fresh.payment_channel.as_deref()),
                        fresh.payment_id.as_deref().or(Some(&fresh.id)),
                    )
                    .await;
                    if let Err(e) = &marked {
                        warn!(error=%e, "xendit refresh: mark_paid failed");
                    } else if matches!(marked, Ok(false)) {
                        info!(payment_id=%payment_id, "xendit refresh: status moved on; paid ignored");
                    } else {
                        // Best-effort settle the linked FeeObligation.
                        let _ = settle_obligation_for_payment(graph, payment_id).await;

                        // Payment-type-specific cascades. application_fee
                        // moves us into the test phase; enrolment_fee
                        // closes the admissions funnel and hands the
                        // applicant to SIS.
                        if let Some(lead_id) = current.lead_id.as_deref() {
                            match current.payment_type.as_str() {
                                "application_fee" => {
                                    set_application_status_for_lead(
                                        graph,
                                        lead_id,
                                        "submitted",
                                        "application_fee_paid",
                                    )
                                    .await;
                                    set_application_status_for_lead(
                                        graph,
                                        lead_id,
                                        "payment_pending",
                                        "application_fee_paid",
                                    )
                                    .await;
                                    cascade_students_to_test_pending(graph, lead_id, payment_id)
                                        .await;
                                }
                                "enrolment_fee" => {
                                    set_application_status_for_lead(
                                        graph,
                                        lead_id,
                                        "offer_stage",
                                        "completed",
                                    )
                                    .await;
                                    cascade_students_on_enrolment_paid(graph, lead_id).await;
                                }
                                _ => {
                                    // term_fee, capital_levy etc. — no
                                    // admissions-funnel side-effect.
                                }
                            }
                        }
                        info!(payment_id=%payment_id, "xendit refresh: marked paid");
                    }
                }
                "EXPIRED" => {
                    if let Err(e) =
                        payment_repository::mark_status(graph, payment_id, "expired").await
                    {
                        warn!(error=%e, "xendit refresh: mark_status expired failed");
                    } else {
                        info!(payment_id=%payment_id, "xendit refresh: marked expired");
                    }
                }
                "PENDING" => { /* no change */ }
                other => {
                    warn!(status=%other, payment_id=%payment_id, "xendit refresh: unknown status");
                }
            }
        }
        Err(e) => {
            // Don't fail the whole request; return the stale local view.
            warn!(error=%e, payment_id=%payment_id, "xendit refresh failed, returning local state");
        }
    }

    fetch_payment(graph, payment_id).await
}

pub async fn handle_webhook(
    graph: &Graph,
    payment_id: &str,
    gateway_status: &str,
    payment_method: Option<&str>,
    receipt_ref: Option<&str>,
) -> Result<(), ServiceError> {
    // Xendit statuses: PAID / EXPIRED / PENDING / SETTLED
    let normalized = gateway_status.to_uppercase();
    let payment = payment_repository::find_by_id(graph, payment_id)
        .await
        .map_err(ServiceError::failed("find failed"))?
        .ok_or_else(|| format!("payment {payment_id} not found"))?;

    match normalized.as_str() {
        "PAID" | "SETTLED" => {
            let applied =
                payment_repository::mark_paid(graph, payment_id, payment_method, receipt_ref)
                    .await
                    .map_err(ServiceError::failed("mark_paid failed"))?;
            if !applied {
                // Late or redelivered callback for a payment that already left
                // `pending` (expired, cancelled, manual review): acknowledge, no-op.
                warn!(payment_id=%payment_id, status=%payment.status, "xendit webhook: paid ignored for non-pending payment");
                return Ok(());
            }
            // Also settle any FeeObligation linked via SETTLED_BY relationship
            settle_obligation_for_payment(graph, payment_id).await?;
            // And advance the Application lifecycle + per-child
            // ApplicantStudent status based on which fee was paid.
            if let Some(lead_id) = payment.lead_id.as_deref() {
                match payment.payment_type.as_str() {
                    "application_fee" => {
                        set_application_status_for_lead(
                            graph,
                            lead_id,
                            "submitted",
                            "application_fee_paid",
                        )
                        .await;
                        set_application_status_for_lead(
                            graph,
                            lead_id,
                            "payment_pending",
                            "application_fee_paid",
                        )
                        .await;
                        cascade_students_to_test_pending(graph, lead_id, payment_id).await;
                    }
                    "enrolment_fee" => {
                        set_application_status_for_lead(graph, lead_id, "offer_stage", "completed")
                            .await;
                        cascade_students_on_enrolment_paid(graph, lead_id).await;
                    }
                    _ => {}
                }
            }
        }
        "EXPIRED" => {
            if !payment_repository::mark_status(graph, payment_id, "expired")
                .await
                .map_err(ServiceError::failed("mark_status failed"))?
            {
                warn!(payment_id=%payment_id, status=%payment.status, "xendit webhook: expired ignored for non-pending payment");
            }
        }
        "PENDING" => {
            // no-op; already pending
        }
        other => {
            warn!(status=%other, payment_id=%payment_id, "unknown webhook status");
        }
    }
    let _ = payment;
    Ok(())
}

async fn apply_paid_side_effects(graph: &Graph, payment: &Payment) -> Result<(), ServiceError> {
    settle_obligation_for_payment(graph, &payment.payment_id).await?;
    if let Some(lead_id) = payment.lead_id.as_deref() {
        match payment.payment_type.as_str() {
            "application_fee" => {
                set_application_status_for_lead(
                    graph,
                    lead_id,
                    "submitted",
                    "application_fee_paid",
                )
                .await;
                set_application_status_for_lead(
                    graph,
                    lead_id,
                    "payment_pending",
                    "application_fee_paid",
                )
                .await;
                cascade_students_to_test_pending(graph, lead_id, &payment.payment_id).await;
            }
            "enrolment_fee" => {
                set_application_status_for_lead(graph, lead_id, "offer_stage", "completed").await;
                cascade_students_on_enrolment_paid(graph, lead_id).await;
            }
            "offer_due_now" => {
                // Confirm the admissions payment gate, but do not create an
                // EnrolledStudent/SIS record here. Handoff remains a separate
                // authorized workflow after verified payment.
                let q = Query::new(
                    "MATCH (o:Offer)-[:PAID_VIA]->(p:Payment {payment_id:$payment_id, status:'paid', payment_type:'offer_due_now'}) \
                     MATCH (s:Student)-[:HAS_OFFER]->(o) \
                     WHERE o.status = 'accepted' \
                       AND p.payment_method IN ['doku','manual_transfer'] \
                       AND o.tenant_id = p.tenant_id \
                       AND o.revision = p.offer_revision \
                       AND o.pricing_snapshot_hash = p.pricing_snapshot_hash \
                     SET o.payment_status='paid', o.paid_at=datetime(), o.updated_at=datetime(), \
                         s.applicantStatus='enrolment_paid', s.updatedAt=datetime()"
                        .to_string(),
                )
                .param("payment_id", payment.payment_id.clone());
                graph
                    .run(q)
                    .await
                    .map_err(ServiceError::failed("offer payment gate update failed"))?;
            }
            _ => {}
        }
    }
    Ok(())
}

async fn settle_obligation_for_payment(
    graph: &Graph,
    payment_id: &str,
) -> Result<(), ServiceError> {
    let q = Query::new(
        "MATCH (f:FeeObligation)-[:SETTLED_BY]->(p:Payment {payment_id:$pid}) \
         SET f.status = 'paid', f.paid_at = datetime() \
         RETURN f.fee_obligation_id AS id"
            .to_string(),
    )
    .param("pid", payment_id.to_string());
    let mut res = graph
        .execute(q)
        .await
        .map_err(ServiceError::failed("settle failed"))?;
    let _ = res.next().await;
    Ok(())
}

fn pretty_payment_type(ty: &str) -> &str {
    match ty {
        "application_fee" => "Registration fee",
        "enrolment_fee" => "Enrolment fee",
        "capital_levy" => "Capital levy",
        "term_fee" => "Term fee",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        calculate_discount_amount, restrict_to_offer_bank_account, select_promotion,
        should_apply_doku_paid_side_effect, validate_doku_callback_contract, PromotionRuleSnapshot,
    };
    use crate::clients::doku::{DokuWebhook, DokuWebhookOrder, DokuWebhookTransaction};
    use crate::repositories::{
        payment_repository::AcceptedOfferSnapshot, payment_settings_repository::PaymentSettings,
    };

    fn offer_settings() -> PaymentSettings {
        serde_json::from_value(serde_json::json!({
            "tenantId": "T1", "xenditEnabled": false, "dokuEnabled": true,
            "manualTransferEnabled": true, "qrisEnabled": true,
            "qrisImageUrl": "https://example.invalid/qris.png", "qrisLabel": "QRIS",
            "qrisInstructions": "", "bankName": "", "bankAccountName": "",
            "bankAccountNumber": "", "instructions": "",
            "manualBankAccounts": [
                {"id": "BANK-A", "bankName": "A", "accountName": "School", "accountNumber": "1", "enabled": true},
                {"id": "BANK-B", "bankName": "B", "accountName": "School", "accountNumber": "2", "enabled": true},
                {"id": "BANK-C", "bankName": "C", "accountName": "School", "accountNumber": "3", "enabled": false}
            ],
            "updatedBy": null, "updatedAt": null
        }))
        .unwrap()
    }

    fn offer(auto_generated: bool, bank_account_id: &str) -> AcceptedOfferSnapshot {
        AcceptedOfferSnapshot {
            auto_generated,
            bank_account_id: bank_account_id.into(),
            offer_id: "OFF-1".into(),
            offer_revision: 1,
            lead_id: "LEAD-1".into(),
            pricing_snapshot_hash: String::new(),
            pricing_snapshot_json: String::new(),
        }
    }

    #[test]
    fn automatic_offer_methods_expose_only_the_offer_bank_account() {
        let settings =
            restrict_to_offer_bank_account(offer_settings(), &offer(true, "BANK-B")).unwrap();
        let ids: Vec<_> = settings
            .manual_bank_accounts
            .iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, ["BANK-B"]);
        assert!(!settings.qris_enabled);
        assert!(!settings.doku_enabled);

        let manual = restrict_to_offer_bank_account(offer_settings(), &offer(false, "")).unwrap();
        assert_eq!(manual.manual_bank_accounts.len(), 3);
        assert!(manual.qris_enabled && manual.doku_enabled);

        assert!(restrict_to_offer_bank_account(offer_settings(), &offer(true, "")).is_err());
        assert!(restrict_to_offer_bank_account(offer_settings(), &offer(true, "BANK-C")).is_err());
        assert!(restrict_to_offer_bank_account(offer_settings(), &offer(true, "BANK-X")).is_err());
    }

    fn rule(discount_type: &str, discount_value: i64) -> PromotionRuleSnapshot {
        PromotionRuleSnapshot {
            promotion_code: "MKT-NADIA".to_string(),
            promotion_rule_id: "PROMO-1".to_string(),
            source: "reference_code".to_string(),
            discount_type: discount_type.to_string(),
            discount_value,
            max_discount_amount: None,
            min_net_amount: None,
        }
    }

    #[test]
    fn fixed_amount_discount_cannot_exceed_gross() {
        let mut rule = rule("fixed_amount", 500_000);
        assert_eq!(calculate_discount_amount(2_000_000, &rule), 500_000);
        rule.discount_value = 3_000_000;
        assert_eq!(calculate_discount_amount(2_000_000, &rule), 2_000_000);
    }

    #[test]
    fn doku_callback_fails_closed_on_amount_currency_or_provider_mismatch() {
        let webhook = DokuWebhook {
            order: DokuWebhookOrder {
                invoice_number: "DS1".into(),
                amount: serde_json::Number::from(3_000_000),
                currency: "IDR".into(),
                status: Some("SUCCESS".into()),
            },
            transaction: Some(DokuWebhookTransaction {
                status: "SUCCESS".into(),
                original_request_id: Some("REQ-1".into()),
                date: None,
            }),
            service: None,
            channel: None,
        };
        assert!(
            validate_doku_callback_contract(3_000_000, "IDR", Some("doku"), "REQ-1", &webhook)
                .is_ok()
        );
        assert!(
            validate_doku_callback_contract(3_000_001, "IDR", Some("doku"), "REQ-1", &webhook)
                .is_err()
        );
        assert!(
            validate_doku_callback_contract(3_000_000, "USD", Some("doku"), "REQ-1", &webhook)
                .is_err()
        );
        assert!(validate_doku_callback_contract(
            3_000_000,
            "IDR",
            Some("xendit"),
            "REQ-1",
            &webhook
        )
        .is_err());
        assert!(
            validate_doku_callback_contract(3_000_000, "IDR", Some("doku"), "REQ-2", &webhook)
                .is_err()
        );
    }

    #[test]
    fn paid_callback_cannot_apply_side_effects_after_terminal_non_paid_state() {
        for terminal_status in ["expired", "failed", "cancelled"] {
            assert!(!should_apply_doku_paid_side_effect(
                true,
                "paid",
                terminal_status
            ));
        }
        assert!(should_apply_doku_paid_side_effect(true, "paid", "paid"));
        assert!(!should_apply_doku_paid_side_effect(false, "paid", "paid"));
    }

    #[test]
    fn percent_discount_honors_max_cap() {
        let mut rule = rule("percent", 25);
        rule.max_discount_amount = Some(300_000);
        assert_eq!(calculate_discount_amount(2_000_000, &rule), 300_000);
    }

    #[test]
    fn min_net_amount_limits_discount() {
        let mut rule = rule("fixed_amount", 900_000);
        rule.min_net_amount = Some(1_500_000);
        assert_eq!(calculate_discount_amount(2_000_000, &rule), 500_000);
    }

    #[test]
    fn unsupported_discount_type_is_zero() {
        let rule = rule("free_text", 100);
        assert_eq!(calculate_discount_amount(2_000_000, &rule), 0);
    }

    fn from(source: &str, code: &str, discount_type: &str, value: i64) -> PromotionRuleSnapshot {
        PromotionRuleSnapshot {
            promotion_code: code.to_string(),
            promotion_rule_id: format!("PROMO-{code}"),
            source: source.to_string(),
            ..rule(discount_type, value)
        }
    }

    #[test]
    fn percent_discount_rounds_down_to_the_rupiah() {
        // 10 % of Rp 1.250.000 is exact.
        assert_eq!(
            calculate_discount_amount(1_250_000, &rule("percent", 10)),
            125_000
        );
        // 33 % of Rp 999.999 = 329.999,67 → Rp 329.999; the family pays
        // Rp 670.000.
        assert_eq!(
            calculate_discount_amount(999_999, &rule("percent", 33)),
            329_999
        );
        // 15 % of Rp 1.333.333 = 199.999,95 → Rp 199.999.
        assert_eq!(
            calculate_discount_amount(1_333_333, &rule("percent", 15)),
            199_999
        );
        // Less than one rupiah is no discount.
        assert_eq!(calculate_discount_amount(99, &rule("percent", 1)), 0);
        // Two children: the percentage is taken from the invoice total.
        assert_eq!(
            calculate_discount_amount(2 * 1_250_000, &rule("percent", 10)),
            250_000
        );
    }

    #[test]
    fn percent_is_capped_at_one_hundred_and_the_total_is_never_negative() {
        for value in [100, 101, 250, i64::MAX] {
            let discount = calculate_discount_amount(1_250_000, &rule("percent", value));
            assert_eq!(discount, 1_250_000, "percent {value}");
            assert_eq!(1_250_000 - discount, 0);
        }
        for (kind, value) in [
            ("percent", -10),
            ("percent", 0),
            ("fixed_amount", -1),
            ("fixed_amount", 0),
        ] {
            assert_eq!(calculate_discount_amount(1_250_000, &rule(kind, value)), 0);
        }
        // A fixed discount larger than the charge is capped at the charge.
        assert_eq!(
            calculate_discount_amount(1_250_000, &rule("fixed_amount", i64::MAX)),
            1_250_000
        );
        // Nothing to discount on an empty or negative gross.
        assert_eq!(
            calculate_discount_amount(0, &rule("fixed_amount", 100_000)),
            0
        );
        assert_eq!(calculate_discount_amount(-5, &rule("percent", 50)), 0);
        // A very large gross does not overflow.
        assert_eq!(
            calculate_discount_amount(i64::MAX, &rule("percent", 50)),
            i64::MAX / 100
        );
    }

    #[test]
    fn a_reference_promotion_and_a_discount_code_never_stack_and_the_larger_wins() {
        let gross = 1_250_000;
        let reference = || from("reference_code", "MKT-NADIA", "fixed_amount", 100_000);
        // Discount code 10 % = 125.000 beats the reference code's 100.000.
        let larger_code = select_promotion(
            gross,
            vec![reference(), from("discount_code", "HEMAT10", "percent", 10)],
        )
        .unwrap();
        assert_eq!(larger_code.promotion_code, "HEMAT10");
        assert_eq!(larger_code.promotion_rule_id, "PROMO-HEMAT10");
        assert_eq!(calculate_discount_amount(gross, &larger_code), 125_000);
        // Discount code 5 % = 62.500 loses to the reference code.
        let larger_reference = select_promotion(
            gross,
            vec![from("discount_code", "HEMAT5", "percent", 5), reference()],
        )
        .unwrap();
        assert_eq!(larger_reference.source, "reference_code");
        assert_eq!(calculate_discount_amount(gross, &larger_reference), 100_000);
        // Whatever the order, the result is one promotion, never the sum.
        for candidates in [
            vec![reference(), from("discount_code", "HEMAT10", "percent", 10)],
            vec![from("discount_code", "HEMAT10", "percent", 10), reference()],
        ] {
            let chosen = select_promotion(gross, candidates).unwrap();
            assert_eq!(chosen.source, "discount_code");
            assert_eq!(gross - calculate_discount_amount(gross, &chosen), 1_125_000);
        }
    }

    #[test]
    fn on_a_tie_the_more_specific_source_is_recorded() {
        let gross = 1_000_000;
        let ten = |source: &str, code: &str| from(source, code, "percent", 10);
        let all = || {
            vec![
                ten("reference_code", "MKT-NADIA"),
                ten("global_ladder", "EARLY-202610"),
                ten("discount_code", "HEMAT10"),
                ten("lead_promotion_code", "STAFF-PICK"),
            ]
        };
        assert_eq!(
            select_promotion(gross, all()).unwrap().source,
            "lead_promotion_code"
        );
        let mut reversed = all();
        reversed.reverse();
        assert_eq!(
            select_promotion(gross, reversed).unwrap().source,
            "lead_promotion_code"
        );
        let without_staff: Vec<_> = all().into_iter().take(3).collect();
        assert_eq!(
            select_promotion(gross, without_staff).unwrap().source,
            "discount_code"
        );
        assert_eq!(
            select_promotion(gross, all().into_iter().take(2).collect())
                .unwrap()
                .source,
            "global_ladder"
        );
    }

    #[test]
    fn a_candidate_that_takes_nothing_off_is_not_recorded() {
        assert!(select_promotion(1_000_000, vec![]).is_none());
        assert!(select_promotion(
            1_000_000,
            vec![
                from("discount_code", "ZERO", "percent", 0),
                from("reference_code", "BAD", "free_text", 10)
            ]
        )
        .is_none());
        assert!(
            select_promotion(0, vec![from("discount_code", "HEMAT10", "percent", 10)]).is_none()
        );
    }

    // P2-16: a paid application fee unlocks only the children it priced.
    #[tokio::test]
    #[ignore = "requires disposable ADMISSIONS_TEST_NEO4J_URI"]
    async fn application_fee_unlocks_only_the_children_it_priced() {
        let graph = neo4rs::Graph::new(
            std::env::var("ADMISSIONS_TEST_NEO4J_URI").unwrap().as_str(),
            "neo4j",
            "test",
        )
        .await
        .unwrap();
        let run = uuid::Uuid::new_v4().simple().to_string();
        let lead = format!("LEAD-fee-{run}");
        let pay = format!("PAY-fee-{run}");
        graph
            .run(
                neo4rs::query(
                    "CREATE (l:Lead {lead_id:$lead}) \
                     CREATE (l)-[:HAS_STUDENT]->(:Student {studentId:$a, applicantStatus:'submitted', createdAt:datetime() - duration('PT1H')}) \
                     CREATE (:Payment {payment_id:$pay, created_at:datetime() - duration('PT30M')}) \
                     CREATE (l)-[:HAS_STUDENT]->(:Student {studentId:$b, applicantStatus:'submitted', createdAt:datetime()})",
                )
                .param("lead", lead.clone())
                .param("pay", pay.clone())
                .param("a", format!("STU-a-{run}"))
                .param("b", format!("STU-b-{run}")),
            )
            .await
            .unwrap();
        super::cascade_students_to_test_pending(&graph, &lead, &pay).await;
        let mut rows = graph
            .execute(
                neo4rs::query(
                    "MATCH (:Lead {lead_id:$lead})-[:HAS_STUDENT]->(s) RETURN s.studentId AS id, s.applicantStatus AS st ORDER BY id",
                )
                .param("lead", lead.clone()),
            )
            .await
            .unwrap();
        let mut got = Vec::new();
        while let Some(r) = rows.next().await.unwrap() {
            got.push(r.get::<String>("st").unwrap());
        }
        assert_eq!(got, ["test_pending", "submitted"]);
        graph
            .run(
                neo4rs::query("MATCH (n) WHERE n.lead_id = $lead OR n.payment_id = $pay OR n.studentId ENDS WITH $run DETACH DELETE n")
                    .param("lead", lead)
                    .param("pay", pay)
                    .param("run", run),
            )
            .await
            .unwrap();
    }
}

// ---- internal helpers ----

struct LeadSnapshot {
    lead_id: String,
    parent_name: String,
    email: String,
    whatsapp: String,
    target_school_preference: String,
}

/// Resolve an `admissionId` to the owning Lead. Accepts either a
/// `LEAD-xxx` id directly, or a `Student.studentId` — in which case
/// we walk back through the `HAS_STUDENT` edge to the parent Lead.
/// This lets the enrolment_fee flow (where the offer is per-student)
/// reuse the same `/invoice` endpoint as the application_fee flow.
async fn fetch_lead(
    graph: &Graph,
    admission_id: &str,
    tenant_id: &str,
) -> Result<Option<LeadSnapshot>, ServiceError> {
    // Try it as a Lead id first — the common case for application_fee.
    let q = Query::new(
        "MATCH (l:Lead {lead_id:$id, tenant_id:$tenant_id}) \
         RETURN l.lead_id AS lead_id, l.parent_name AS parent_name, l.email AS email, \
                coalesce(l.whatsapp, l.mobile, '') AS whatsapp, \
                l.target_school_preference AS school \
         LIMIT 1"
            .to_string(),
    )
    .param("id", admission_id.to_string())
    .param("tenant_id", tenant_id.to_string());
    let mut result = graph
        .execute(q)
        .await
        .map_err(ServiceError::failed("lead fetch"))?;
    if let Some(row) = result
        .next()
        .await
        .map_err(ServiceError::failed("lead fetch row"))?
    {
        return Ok(Some(LeadSnapshot {
            lead_id: row.get("lead_id").unwrap_or_default(),
            parent_name: row.get("parent_name").unwrap_or_default(),
            email: row.get("email").unwrap_or_default(),
            whatsapp: row.get("whatsapp").unwrap_or_default(),
            target_school_preference: row.get("school").unwrap_or_default(),
        }));
    }

    // Fall back: treat it as a Student id and walk back to the Lead.
    // Enrolment-fee flow passes the student id because the Offer is
    // per-kid, not per-application.
    let q = Query::new(
        "MATCH (l:Lead {tenant_id:$tenant_id})-[:HAS_STUDENT]->(Student {studentId:$id}) \
         RETURN l.lead_id AS lead_id, l.parent_name AS parent_name, l.email AS email, \
                coalesce(l.whatsapp, l.mobile, '') AS whatsapp, \
                l.target_school_preference AS school \
         LIMIT 1"
            .to_string(),
    )
    .param("id", admission_id.to_string())
    .param("tenant_id", tenant_id.to_string());
    let mut result = graph
        .execute(q)
        .await
        .map_err(ServiceError::failed("lead fetch by student"))?;
    if let Some(row) = result
        .next()
        .await
        .map_err(ServiceError::failed("lead fetch by student row"))?
    {
        Ok(Some(LeadSnapshot {
            lead_id: row.get("lead_id").unwrap_or_default(),
            parent_name: row.get("parent_name").unwrap_or_default(),
            email: row.get("email").unwrap_or_default(),
            whatsapp: row.get("whatsapp").unwrap_or_default(),
            target_school_preference: row.get("school").unwrap_or_default(),
        }))
    } else {
        Ok(None)
    }
}
