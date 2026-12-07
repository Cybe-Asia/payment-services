//! Plans and subscriptions of TWSI's tenants (ADR 0034 B1, `docs/platform-billing.md`): wire types and the
//! checks that need no graph.
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// The SIS registry module keys (`sis-services/docs/TENANT_REGISTRY.md`); keep in step with SIS `MODULES`.
pub const MODULES: [&str; 8] = [
    "admissions",
    "school_billing",
    "shop",
    "messaging",
    "learning",
    "live_class",
    "ai_assistant",
    "student_check_in",
];
pub const CURRENCIES: [&str; 3] = ["IDR", "CAD", "USD"];
/// Largest price in minor units (Rp 10 miliar, CAD/USD 100 million).
pub(super) const MAX_PRICE: i64 = 1_000_000_000_000;
pub(super) const MAX_STUDENTS: i64 = 100_000;

pub(super) fn text(v: &str, max: usize) -> bool {
    !v.trim().is_empty() && v.chars().count() <= max && !v.chars().any(char::is_control)
}
/// Starts with a letter, so the Console can write it into the registry `plan` (SIS `PLAN_KEY`).
pub fn plan_id(v: &str) -> bool {
    (2..=40).contains(&v.len())
        && v.starts_with(|c: char| c.is_ascii_lowercase())
        && v.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
/// Registry ids as SIS takes them (`TENANT-001`).
pub fn tenant_id(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
pub(super) fn date(v: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(v, "%Y-%m-%d")
        .ok()
        .filter(|d| d.format("%Y-%m-%d").to_string() == v)
}
fn email(v: &str) -> bool {
    let Some((local, domain)) = v.split_once('@') else {
        return false;
    };
    v.len() <= 254
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        && v.chars().all(|c| c.is_ascii_graphic())
}
/// Distinct known module keys, sorted; `None` when any is unknown or repeated.
pub fn modules(keys: &[String]) -> Option<Vec<String>> {
    let mut sorted: Vec<String> = keys.to_vec();
    sorted.sort();
    sorted.dedup();
    (sorted.len() == keys.len() && sorted.iter().all(|k| MODULES.contains(&k.as_str())))
        .then_some(sorted)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Price {
    pub currency: String,
    pub per_student: Option<i64>,
    pub per_school: Option<i64>,
}

/// The stored plan, as the API shows it without version and stamps.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanRecord {
    pub name: String,
    pub modules: Vec<String>,
    pub pricing_basis: String,
    pub billing_period: String,
    pub prices: Vec<Price>,
    pub active: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanInput {
    pub expected_version: i64,
    #[serde(flatten)]
    pub record: PlanRecord,
}

impl PlanRecord {
    /// The record to store (modules and prices sorted, name trimmed), or `None` when invalid.
    pub fn validated(mut self) -> Option<Self> {
        self.name = self.name.trim().to_owned();
        self.modules = modules(&self.modules).filter(|m| !m.is_empty())?;
        let per_student = match self.pricing_basis.as_str() {
            "per_student" => true,
            "per_school" => false,
            _ => return None,
        };
        let positive = |v: Option<i64>| v.is_some_and(|v| v > 0 && v <= MAX_PRICE);
        let prices_ok = (1..=CURRENCIES.len()).contains(&self.prices.len())
            && self.prices.iter().all(|p| {
                CURRENCIES.contains(&p.currency.as_str())
                    && if per_student {
                        positive(p.per_student)
                            && (p.per_school.is_none() || positive(p.per_school))
                    } else {
                        positive(p.per_school) && p.per_student.is_none()
                    }
            });
        self.prices.sort_by(|a, b| a.currency.cmp(&b.currency));
        let distinct = self
            .prices
            .windows(2)
            .all(|w| w[0].currency != w[1].currency);
        (text(&self.name, 80)
            && ["annual", "term", "monthly"].contains(&self.billing_period.as_str())
            && prices_ok
            && distinct)
            .then_some(self)
    }
    pub fn prices_currency(&self, currency: &str) -> bool {
        self.prices.iter().any(|p| p.currency == currency)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BillingProfile {
    pub legal_name: String,
    pub address_lines: Vec<String>,
    pub tax_id: Option<String>,
    pub emails: Vec<String>,
}

/// The stored subscription, as the API shows it without tenant, effective modules, version and stamps.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubscriptionRecord {
    pub kind: String,
    pub plan_id: Option<String>,
    pub add_ons: Vec<String>,
    pub currency: Option<String>,
    pub committed_students: i64,
    pub term_start: Option<String>,
    pub term_end: Option<String>,
    pub trial_ends_at: Option<String>,
    pub status: String,
    pub billing_profile: Option<BillingProfile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubscriptionInput {
    pub expected_version: i64,
    #[serde(flatten)]
    pub record: SubscriptionRecord,
}

impl SubscriptionRecord {
    /// TENANT-001: no invoices, every module (ADR 0034 §9).
    pub fn internal() -> Self {
        Self {
            kind: "internal".into(),
            plan_id: None,
            add_ons: vec![],
            currency: None,
            committed_students: 0,
            term_start: None,
            term_end: None,
            trial_ends_at: None,
            status: "active".into(),
            billing_profile: None,
        }
    }

    /// The record to store (add-ons sorted, texts trimmed), or `None` when invalid on its own. The plan checks
    /// (exists, active, prices the currency, add-ons outside the plan) need the graph and run in the handler.
    pub fn validated(mut self) -> Option<Self> {
        if !["trialing", "active"].contains(&self.status.as_str())
            || (self.status == "trialing") != self.trial_ends_at.is_some()
            || self
                .trial_ends_at
                .as_deref()
                .is_some_and(|d| date(d).is_none())
        {
            return None;
        }
        match self.kind.as_str() {
            "internal" => {
                let internal = Self {
                    status: self.status.clone(),
                    trial_ends_at: self.trial_ends_at.clone(),
                    ..Self::internal()
                };
                (self == internal).then_some(self)
            }
            "billed" => {
                self.add_ons = modules(&self.add_ons)?;
                let start = self.term_start.as_deref().and_then(date)?;
                let end = self.term_end.as_deref().and_then(date)?;
                let profile = self.billing_profile.as_mut()?;
                profile.legal_name = profile.legal_name.trim().to_owned();
                profile.address_lines = profile
                    .address_lines
                    .iter()
                    .map(|l| l.trim().to_owned())
                    .collect();
                profile.tax_id = profile
                    .tax_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned);
                profile.emails = profile
                    .emails
                    .iter()
                    .map(|e| e.trim().to_ascii_lowercase())
                    .collect();
                let mut emails = profile.emails.clone();
                emails.sort();
                emails.dedup();
                let profile_ok = text(&profile.legal_name, 160)
                    && profile.address_lines.len() <= 4
                    && profile.address_lines.iter().all(|l| text(l, 120))
                    && profile.tax_id.as_deref().is_none_or(|t| text(t, 40))
                    && (1..=5).contains(&profile.emails.len())
                    && emails.len() == profile.emails.len()
                    && profile.emails.iter().all(|e| email(e));
                (self.plan_id.as_deref().is_some_and(plan_id)
                    && self
                        .currency
                        .as_deref()
                        .is_some_and(|c| CURRENCIES.contains(&c))
                    && (0..=MAX_STUDENTS).contains(&self.committed_students)
                    && start < end
                    && profile_ok)
                    .then_some(self)
            }
            _ => None,
        }
    }

    /// Billed: sorted plan modules ∪ add-ons; internal: `[]`, which the registry reads as every module.
    pub fn effective_modules(&self, plan: Option<&PlanRecord>) -> Vec<String> {
        if self.kind == "internal" {
            return vec![];
        }
        let mut all: Vec<String> = plan.map(|p| p.modules.clone()).unwrap_or_default();
        all.extend(self.add_ons.iter().cloned());
        all.sort();
        all.dedup();
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(v: serde_json::Value) -> Option<PlanRecord> {
        serde_json::from_value::<PlanRecord>(v).ok()?.validated()
    }
    fn base_plan() -> serde_json::Value {
        json!({"name": " Core ", "modules": ["shop", "admissions"], "pricingBasis": "per_student",
               "billingPeriod": "annual", "prices": [{"currency": "IDR", "perStudent": 100, "perSchool": null}],
               "active": true})
    }
    fn sub(v: serde_json::Value) -> Option<SubscriptionRecord> {
        serde_json::from_value::<SubscriptionRecord>(v)
            .ok()?
            .validated()
    }
    fn billed() -> serde_json::Value {
        json!({"kind": "billed", "planId": "core", "addOns": ["learning"], "currency": "CAD", "committedStudents": 300,
               "termStart": "2027-01-01", "termEnd": "2027-12-31", "trialEndsAt": null, "status": "active",
               "billingProfile": {"legalName": "Braemar College", "addressLines": ["Toronto"], "taxId": null,
                                  "emails": ["Billing@School.example"]}})
    }

    #[test]
    fn a_plan_is_trimmed_sorted_and_never_empty() {
        let p = plan(base_plan()).unwrap();
        assert_eq!(p.name, "Core");
        assert_eq!(p.modules, ["admissions", "shop"]);
        let with = |k: &str, v: serde_json::Value| {
            let mut b = base_plan();
            b[k] = v;
            plan(b)
        };
        assert!(
            with("modules", json!([])).is_none(),
            "[] would mean every module"
        );
        assert!(with("modules", json!(["shop", "shop"])).is_none());
        assert!(with("modules", json!(["payroll"])).is_none());
        assert!(with("pricingBasis", json!("per_seat")).is_none());
        assert!(with("billingPeriod", json!("weekly")).is_none());
        assert!(with("prices", json!([])).is_none());
        assert!(with(
            "prices",
            json!([{"currency": "EUR", "perStudent": 1, "perSchool": null}])
        )
        .is_none());
        assert!(with(
            "prices",
            json!([{"currency": "IDR", "perStudent": 0, "perSchool": null}])
        )
        .is_none());
        assert!(with(
            "prices",
            json!([{"currency": "IDR", "perStudent": 1, "perSchool": null},
                                      {"currency": "IDR", "perStudent": 2, "perSchool": null}])
        )
        .is_none());
        let mut school = base_plan();
        school["pricingBasis"] = json!("per_school");
        school["prices"] = json!([{"currency": "CAD", "perStudent": null, "perSchool": 5}]);
        assert!(plan(school.clone()).is_some());
        school["prices"] = json!([{"currency": "CAD", "perStudent": 1, "perSchool": 5}]);
        assert!(
            plan(school).is_none(),
            "a per-school plan has no per-student price"
        );
    }

    #[test]
    fn a_billed_subscription_needs_plan_currency_term_and_profile() {
        let s = sub(billed()).unwrap();
        assert_eq!(
            s.billing_profile.unwrap().emails,
            ["billing@school.example"]
        );
        let with = |k: &str, v: serde_json::Value| {
            let mut b = billed();
            b[k] = v;
            sub(b)
        };
        assert!(with("planId", json!(null)).is_none());
        assert!(with("currency", json!("EUR")).is_none());
        assert!(
            with("termEnd", json!("2026-12-31")).is_none(),
            "the term ends after it starts"
        );
        assert!(with("termStart", json!("2027-02-30")).is_none());
        assert!(with("billingProfile", json!(null)).is_none());
        assert!(with("addOns", json!(["learning", "learning"])).is_none());
        assert!(with("committedStudents", json!(-1)).is_none());
        assert!(
            with("status", json!("suspended")).is_none(),
            "B3 adds the other statuses"
        );
        assert!(
            with("status", json!("trialing")).is_none(),
            "a trial has an end date"
        );
        let mut trial = billed();
        trial["status"] = json!("trialing");
        trial["trialEndsAt"] = json!("2027-01-31");
        assert!(sub(trial).is_some());
        let mut bad_email = billed();
        bad_email["billingProfile"]["emails"] = json!(["not-an-address"]);
        assert!(sub(bad_email).is_none());
    }

    #[test]
    fn internal_means_no_plan_and_every_module() {
        let internal = serde_json::to_value(SubscriptionRecord::internal()).unwrap();
        let s = sub(internal.clone()).unwrap();
        assert!(s.effective_modules(None).is_empty());
        let mut with_plan = internal;
        with_plan["planId"] = json!("core");
        assert!(sub(with_plan).is_none());
    }

    #[test]
    fn plan_ids_start_with_a_letter() {
        assert!(plan_id("core-2027"));
        assert!(
            !plan_id("2027-core"),
            "the registry plan key starts with a letter"
        );
        assert!(!plan_id("Core") && !plan_id("c") && !plan_id(&"c".repeat(41)));
    }

    #[test]
    fn effective_modules_are_plan_and_add_ons() {
        let p = plan(base_plan()).unwrap();
        let s = sub(billed()).unwrap();
        assert_eq!(
            s.effective_modules(Some(&p)),
            ["admissions", "learning", "shop"]
        );
    }
}
