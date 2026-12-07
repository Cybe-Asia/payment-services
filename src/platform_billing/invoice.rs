//! ADR 0034 B2: the seller, invoice drafts, money and the finance CSV, i.e. everything about invoices that needs no
//! graph. Contract: `docs/platform-billing.md` "Slice B2".
use super::model::{
    date, text, BillingProfile, PlanRecord, SubscriptionRecord, CURRENCIES, MAX_PRICE, MAX_STUDENTS,
};
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

/// The seller's node key: TWSI is the only seller.
pub const SELLER_ID: &str = "TWSI";
const MAX_LINES: usize = 10;
const MAX_QUANTITY: i64 = 100_000;
/// Largest invoice total in minor units: below 2^53, so JavaScript clients read every amount exactly.
const MAX_TOTAL: i64 = 1_000_000_000_000_000;
const REASON: std::ops::RangeInclusive<usize> = 10..=500;

/// Invoice and credit-note number prefixes: `TWSI/INV`.
fn prefix(v: &str) -> bool {
    (1..=20).contains(&v.len())
        && v.starts_with(|c: char| c.is_ascii_uppercase() || c.is_ascii_digit())
        && v.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'/' || b == b'-')
}
pub fn reason(v: &str) -> bool {
    REASON.contains(&v.trim().chars().count()) && !v.chars().any(|c| c.is_control() && c != '\n')
}
pub fn issue_key(v: &str) -> bool {
    (8..=64).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
fn tax_code(v: &str) -> bool {
    (1..=20).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._%-".contains(&b))
}

/// Today in Asia/Jakarta: issue dates, numbering years and "not after today" checks.
pub fn today() -> NaiveDate {
    let jakarta = chrono::FixedOffset::east_opt(7 * 3600).expect("UTC+7 is a valid offset");
    chrono::Utc::now().with_timezone(&jakarta).date_naive()
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Instructions {
    pub currency: String,
    pub lines: Vec<String>,
}

/// TWSI's own details as the operator entered them.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SellerRecord {
    pub legal_name: String,
    pub address_lines: Vec<String>,
    pub tax_id: Option<String>,
    pub invoice_prefix: String,
    pub credit_note_prefix: String,
    pub payment_instructions: Vec<Instructions>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SellerInput {
    pub expected_version: i64,
    #[serde(flatten)]
    pub record: SellerRecord,
}

fn trimmed(lines: &mut [String]) {
    for l in lines.iter_mut() {
        *l = l.trim().to_owned();
    }
}

impl SellerRecord {
    pub fn validated(mut self) -> Option<Self> {
        self.legal_name = self.legal_name.trim().to_owned();
        trimmed(&mut self.address_lines);
        self.tax_id = self
            .tax_id
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        for i in &mut self.payment_instructions {
            trimmed(&mut i.lines);
        }
        self.payment_instructions
            .sort_by(|a, b| a.currency.cmp(&b.currency));
        let instructions_ok = self.payment_instructions.len() <= CURRENCIES.len()
            && self
                .payment_instructions
                .windows(2)
                .all(|w| w[0].currency != w[1].currency)
            && self.payment_instructions.iter().all(|i| {
                CURRENCIES.contains(&i.currency.as_str())
                    && (1..=6).contains(&i.lines.len())
                    && i.lines.iter().all(|l| text(l, 120))
            });
        (text(&self.legal_name, 160)
            && self.address_lines.len() <= 4
            && self.address_lines.iter().all(|l| text(l, 120))
            && self.tax_id.as_deref().is_none_or(|t| text(t, 40))
            && prefix(&self.invoice_prefix)
            && prefix(&self.credit_note_prefix)
            && self.invoice_prefix != self.credit_note_prefix
            && instructions_ok)
            .then_some(self)
    }
    pub fn instructions(&self, currency: &str) -> Option<&[String]> {
        self.payment_instructions
            .iter()
            .find(|i| i.currency == currency)
            .map(|i| i.lines.as_slice())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StudentsOverride {
    pub count: i64,
    pub reason: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaxInput {
    pub code: String,
    pub rate_basis_points: i64,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtraLine {
    pub description: String,
    pub quantity: i64,
    pub unit_amount: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InvoiceInput {
    #[serde(default)]
    pub issue_key: Option<String>,
    pub subscription_version: i64,
    pub period_start: String,
    pub period_end: String,
    pub due_date: String,
    pub counted_students: Option<i64>,
    pub students_override: Option<StudentsOverride>,
    pub tax: Option<TaxInput>,
    pub extra_lines: Vec<ExtraLine>,
    /// Issue although an invoice that is not void covers the same period; 10–500 characters, audited.
    #[serde(default)]
    pub duplicate_period_reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InvoicePlan {
    pub plan_id: String,
    pub name: String,
    pub pricing_basis: String,
    pub billing_period: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Students {
    pub committed: i64,
    pub counted: Option<i64>,
    pub used: Option<i64>,
    pub override_reason: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SellerSnapshot {
    pub legal_name: String,
    pub address_lines: Vec<String>,
    pub tax_id: Option<String>,
    pub payment_instructions: Vec<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Line {
    pub description: String,
    pub quantity: i64,
    pub unit_amount: i64,
    pub amount: i64,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Tax {
    pub code: String,
    pub rate_basis_points: i64,
    pub amount: i64,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Voided {
    pub at: String,
    pub by: String,
    pub reason: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Emailed {
    pub at: String,
    pub to: Vec<String>,
}

/// An invoice as the API shows it. The issued content is stored once as JSON; status, amounts settled, void,
/// email and version live on the node and are laid over it on every read.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Invoice {
    pub id: Option<String>,
    pub tenant_id: String,
    pub number: Option<String>,
    pub reference: Option<String>,
    pub status: String,
    pub currency: String,
    pub issue_date: String,
    pub due_date: String,
    pub period_start: String,
    pub period_end: String,
    pub plan: InvoicePlan,
    pub students: Students,
    pub seller: SellerSnapshot,
    pub buyer: BillingProfile,
    pub lines: Vec<Line>,
    pub subtotal: i64,
    pub tax: Option<Tax>,
    pub total: i64,
    pub credited: i64,
    pub paid: i64,
    pub balance: i64,
    pub issued_at: Option<String>,
    pub issued_by: Option<String>,
    pub voided: Option<Voided>,
    pub emailed: Option<Emailed>,
    pub version: i64,
}

/// Why a draft cannot be computed; each maps to one refusal code.
#[derive(Debug, PartialEq)]
pub enum DraftError {
    Invalid,
    NotBilled,
    CurrencyNotPriced,
    InstructionsMissing,
}

/// Tax on `subtotal` at `bp` basis points, half up, to whole rupiah for IDR (100 minor units) and to the cent otherwise.
pub fn tax_amount(subtotal: i64, bp: i64, currency: &str) -> Option<i64> {
    let unit: i128 = if currency == "IDR" { 100 } else { 1 };
    let denom = 10_000 * unit;
    let raw = i128::from(subtotal).checked_mul(i128::from(bp))?;
    i64::try_from((raw + denom / 2) / denom * unit).ok()
}

fn line(description: String, quantity: i64, unit_amount: i64) -> Option<Line> {
    Some(Line {
        description,
        quantity,
        unit_amount,
        amount: quantity.checked_mul(unit_amount)?,
    })
}

/// The invoice a subscription and its plan produce for one billing period (status `draft`, no id or number).
pub fn draft(
    tenant: &str,
    sub: &SubscriptionRecord,
    plan_id: &str,
    plan: &PlanRecord,
    seller: &SellerRecord,
    input: &InvoiceInput,
    today: NaiveDate,
) -> Result<Invoice, DraftError> {
    use DraftError::*;
    if sub.kind != "billed" {
        return Err(NotBilled);
    }
    let (Some(currency), Some(buyer)) = (sub.currency.clone(), sub.billing_profile.clone()) else {
        return Err(NotBilled);
    };
    let price = plan
        .prices
        .iter()
        .find(|p| p.currency == currency)
        .ok_or(CurrencyNotPriced)?;
    let instructions = seller.instructions(&currency).ok_or(InstructionsMissing)?;
    let per_student = plan.pricing_basis == "per_student";
    let (start, end, due) = (
        date(&input.period_start).ok_or(Invalid)?,
        date(&input.period_end).ok_or(Invalid)?,
        date(&input.due_date).ok_or(Invalid)?,
    );
    let override_ok = input
        .students_override
        .as_ref()
        .is_none_or(|o| per_student && (0..=MAX_STUDENTS).contains(&o.count) && reason(&o.reason));
    let tax_ok = input
        .tax
        .as_ref()
        .is_none_or(|t| tax_code(&t.code) && (0..=10_000).contains(&t.rate_basis_points));
    let extras_ok = input.extra_lines.len() <= MAX_LINES
        && input.extra_lines.iter().all(|l| {
            text(&l.description, 200)
                && (1..=MAX_QUANTITY).contains(&l.quantity)
                && (1..=MAX_PRICE).contains(&l.unit_amount)
        });
    if start >= end
        || due < today
        || input
            .counted_students
            .is_some_and(|c| !(0..=MAX_STUDENTS).contains(&c))
        || !override_ok
        || !tax_ok
        || !extras_ok
        || input.issue_key.as_deref().is_some_and(|k| !issue_key(k))
    {
        return Err(Invalid);
    }

    let mut lines = Vec::new();
    let used = if per_student {
        let n = match &input.students_override {
            Some(o) => o.count,
            None => sub
                .committed_students
                .max(input.counted_students.unwrap_or(0)),
        };
        let unit = price.per_student.ok_or(Invalid)?;
        lines.push(line(format!("{}, {n} students", plan.name), n, unit).ok_or(Invalid)?);
        if let Some(fee) = price.per_school {
            lines.push(line("Platform fee".into(), 1, fee).ok_or(Invalid)?);
        }
        Some(n)
    } else {
        lines.push(line(plan.name.clone(), 1, price.per_school.ok_or(Invalid)?).ok_or(Invalid)?);
        None
    };
    for l in &input.extra_lines {
        lines
            .push(line(l.description.trim().to_owned(), l.quantity, l.unit_amount).ok_or(Invalid)?);
    }
    let subtotal = lines
        .iter()
        .try_fold(0i64, |sum, l| sum.checked_add(l.amount))
        .ok_or(Invalid)?;
    let tax = match &input.tax {
        Some(t) => Some(Tax {
            code: t.code.clone(),
            rate_basis_points: t.rate_basis_points,
            amount: tax_amount(subtotal, t.rate_basis_points, &currency).ok_or(Invalid)?,
        }),
        None => None,
    };
    let total = subtotal
        .checked_add(tax.as_ref().map_or(0, |t| t.amount))
        .filter(|t| *t <= MAX_TOTAL)
        .ok_or(Invalid)?;
    Ok(Invoice {
        id: None,
        tenant_id: tenant.to_owned(),
        number: None,
        reference: None,
        status: "draft".into(),
        currency,
        issue_date: today.format("%Y-%m-%d").to_string(),
        due_date: input.due_date.clone(),
        period_start: input.period_start.clone(),
        period_end: input.period_end.clone(),
        plan: InvoicePlan {
            plan_id: plan_id.to_owned(),
            name: plan.name.clone(),
            pricing_basis: plan.pricing_basis.clone(),
            billing_period: plan.billing_period.clone(),
        },
        students: Students {
            committed: sub.committed_students,
            counted: input.counted_students,
            used,
            override_reason: input
                .students_override
                .as_ref()
                .map(|o| o.reason.trim().to_owned()),
        },
        seller: SellerSnapshot {
            legal_name: seller.legal_name.clone(),
            address_lines: seller.address_lines.clone(),
            tax_id: seller.tax_id.clone(),
            payment_instructions: instructions.to_vec(),
        },
        buyer,
        lines,
        subtotal,
        tax,
        total,
        credited: 0,
        paid: 0,
        balance: total,
        issued_at: None,
        issued_by: None,
        voided: None,
        emailed: None,
        version: 0,
    })
}

/// The numbering year of an issue date.
pub fn year(issue_date: &str) -> i32 {
    date(issue_date).map_or(0, |d| d.year())
}

fn grouped(whole: i64, sep: char) -> String {
    let digits = whole.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(c);
    }
    out
}
/// Minor units for people: `Rp 1.500.000` (cents only when not zero), `CAD 1,234.56`.
pub fn money(amount: i64, currency: &str) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    let (whole, cents) = (amount.abs() / 100, amount.abs() % 100);
    if currency == "IDR" {
        let cents = if cents == 0 {
            String::new()
        } else {
            format!(",{cents:02}")
        };
        format!("{sign}Rp {}{cents}", grouped(whole, '.'))
    } else {
        format!("{sign}{currency} {}.{cents:02}", grouped(whole, ','))
    }
}
/// Minor units for the CSV: `1500000.00`.
pub fn decimal(amount: i64) -> String {
    let sign = if amount < 0 { "-" } else { "" };
    format!("{sign}{}.{:02}", amount.abs() / 100, amount.abs() % 100)
}
/// One CSV cell: formula starters neutralised, quoted when needed.
pub fn csv_cell(v: &str) -> String {
    let v = if v.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{v}")
    } else {
        v.to_owned()
    };
    if v.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seller() -> SellerRecord {
        serde_json::from_value::<SellerRecord>(
            json!({"legalName": " PT Contoh ", "addressLines": ["Jakarta "],
            "taxId": " ", "invoicePrefix": "TWSI/INV", "creditNotePrefix": "TWSI/CN",
            "paymentInstructions": [{"currency": "IDR", "lines": ["Bank Contoh", "123"]},
                                    {"currency": "CAD", "lines": ["Wire to 456"]}]}),
        )
        .unwrap()
        .validated()
        .unwrap()
    }
    fn plan(basis: &str) -> PlanRecord {
        let per_student = basis == "per_student";
        serde_json::from_value(json!({"name": "Core", "modules": ["admissions"], "pricingBasis": basis,
            "billingPeriod": "annual", "prices": [{"currency": "IDR",
                "perStudent": if per_student { json!(15_000_000) } else { json!(null) },
                "perSchool": 200_000_000_i64},
              {"currency": "CAD", "perStudent": if per_student { json!(12_345) } else { json!(null) },
                "perSchool": if per_student { json!(null) } else { json!(500_000) }}], "active": true}))
        .unwrap()
    }
    fn sub(currency: &str) -> SubscriptionRecord {
        serde_json::from_value(json!({"kind": "billed", "planId": "core", "addOns": [], "currency": currency,
            "committedStudents": 100, "termStart": "2027-01-01", "termEnd": "2027-12-31", "trialEndsAt": null,
            "status": "active", "billingProfile": {"legalName": "Yayasan Contoh", "addressLines": [], "taxId": null,
            "emails": ["finance@contoh.example"]}}))
        .unwrap()
    }
    fn input() -> InvoiceInput {
        serde_json::from_value(json!({"subscriptionVersion": 1, "periodStart": "2027-01-01",
            "periodEnd": "2027-12-31", "dueDate": "2027-01-31", "countedStudents": 120, "studentsOverride": null,
            "tax": {"code": "PPN", "rateBasisPoints": 1100}, "extraLines": []}))
        .unwrap()
    }
    fn day(v: &str) -> NaiveDate {
        date(v).unwrap()
    }

    #[test]
    fn the_seller_is_trimmed_and_checked() {
        let s = seller();
        assert_eq!(
            (s.legal_name.as_str(), s.tax_id.as_deref()),
            ("PT Contoh", None)
        );
        assert_eq!(s.payment_instructions[0].currency, "CAD", "sorted");
        let mut bad = s.clone();
        bad.credit_note_prefix = bad.invoice_prefix.clone();
        assert!(bad.validated().is_none(), "one sequence per prefix");
        let mut bad = s.clone();
        bad.invoice_prefix = "twsi/inv".into();
        assert!(bad.validated().is_none());
        let mut bad = s;
        bad.payment_instructions[1].currency = "CAD".into();
        assert!(bad.validated().is_none(), "one entry per currency");
    }

    #[test]
    fn per_student_uses_the_larger_count_plus_fee_and_tax() {
        let i = draft(
            "TENANT-X",
            &sub("IDR"),
            "core",
            &plan("per_student"),
            &seller(),
            &input(),
            day("2027-01-01"),
        )
        .unwrap();
        assert_eq!(i.students.used, Some(120), "counted 120 > committed 100");
        assert_eq!(i.lines.len(), 2);
        assert_eq!(i.lines[0].amount, 120 * 15_000_000);
        assert_eq!(i.subtotal, 120 * 15_000_000 + 200_000_000);
        // 11 % of Rp 20.000.000 = Rp 2.200.000, whole rupiah.
        assert_eq!(i.tax.as_ref().unwrap().amount, 220_000_000);
        assert_eq!(
            (i.total, i.balance, i.status.as_str()),
            (i.subtotal + 220_000_000, i.total, "draft")
        );
        assert_eq!(i.seller.payment_instructions, ["Bank Contoh", "123"]);

        let mut low = input();
        low.counted_students = Some(10);
        let i = draft(
            "T",
            &sub("IDR"),
            "core",
            &plan("per_student"),
            &seller(),
            &low,
            day("2027-01-01"),
        )
        .unwrap();
        assert_eq!(i.students.used, Some(100), "the committed minimum");
        low.students_override = Some(StudentsOverride {
            count: 90,
            reason: "SIS import not finished".into(),
        });
        let i = draft(
            "T",
            &sub("IDR"),
            "core",
            &plan("per_student"),
            &seller(),
            &low,
            day("2027-01-01"),
        )
        .unwrap();
        assert_eq!(
            (i.students.used, i.students.override_reason.as_deref()),
            (Some(90), Some("SIS import not finished"))
        );
    }

    #[test]
    fn per_school_and_cad_round_to_the_cent() {
        let mut inp = input();
        inp.tax = Some(TaxInput {
            code: "HST".into(),
            rate_basis_points: 1300,
        });
        inp.extra_lines = vec![ExtraLine {
            description: "Live class add-on".into(),
            quantity: 1,
            unit_amount: 1,
        }];
        let i = draft(
            "T",
            &sub("CAD"),
            "core",
            &plan("per_school"),
            &seller(),
            &inp,
            day("2027-01-01"),
        )
        .unwrap();
        assert_eq!(i.students.used, None);
        assert_eq!(i.subtotal, 500_001);
        assert_eq!(
            i.tax.unwrap().amount,
            65_000,
            "500001 × 13 % = 65000.13 → 65000"
        );
        inp.students_override = Some(StudentsOverride {
            count: 1,
            reason: "not on per-school plans".into(),
        });
        assert_eq!(
            draft(
                "T",
                &sub("CAD"),
                "core",
                &plan("per_school"),
                &seller(),
                &inp,
                day("2027-01-01")
            ),
            Err(DraftError::Invalid)
        );
    }

    #[test]
    fn drafts_refuse_what_cannot_be_invoiced() {
        let (p, s, today) = (plan("per_student"), seller(), day("2027-01-01"));
        assert_eq!(
            draft(
                "T",
                &SubscriptionRecord::internal(),
                "core",
                &p,
                &s,
                &input(),
                today
            ),
            Err(DraftError::NotBilled)
        );
        assert_eq!(
            draft("T", &sub("USD"), "core", &p, &s, &input(), today),
            Err(DraftError::CurrencyNotPriced)
        );
        let mut no_cad = s.clone();
        no_cad.payment_instructions.retain(|i| i.currency != "CAD");
        assert_eq!(
            draft("T", &sub("CAD"), "core", &p, &no_cad, &input(), today),
            Err(DraftError::InstructionsMissing)
        );
        let bad = |f: &dyn Fn(&mut InvoiceInput)| {
            let mut i = input();
            f(&mut i);
            draft("T", &sub("IDR"), "core", &p, &s, &i, today)
        };
        assert_eq!(
            bad(&|i| i.period_end = "2027-01-01".into()),
            Err(DraftError::Invalid)
        );
        assert_eq!(
            bad(&|i| i.due_date = "2026-12-31".into()),
            Err(DraftError::Invalid),
            "due before today"
        );
        assert_eq!(
            bad(&|i| i.tax = Some(TaxInput {
                code: "PPN".into(),
                rate_basis_points: 10_001
            })),
            Err(DraftError::Invalid)
        );
        assert_eq!(
            bad(&|i| i.issue_key = Some("short".into())),
            Err(DraftError::Invalid)
        );
        assert_eq!(
            bad(&|i| i.students_override = Some(StudentsOverride {
                count: 1,
                reason: "short".into()
            })),
            Err(DraftError::Invalid),
            "an override needs a reason"
        );
        assert_eq!(
            bad(&|i| i.extra_lines = vec![ExtraLine {
                description: "x".into(),
                quantity: 1,
                unit_amount: 0
            }]),
            Err(DraftError::Invalid)
        );
        assert_eq!(
            bad(&|i| i.extra_lines = vec![
                ExtraLine {
                    description: "x".into(),
                    quantity: MAX_QUANTITY,
                    unit_amount: MAX_PRICE
                };
                10
            ]),
            Err(DraftError::Invalid),
            "a total JavaScript cannot read exactly is refused"
        );
    }

    #[test]
    fn money_and_csv() {
        assert_eq!(money(150_000_000, "IDR"), "Rp 1.500.000");
        assert_eq!(money(150_000_050, "IDR"), "Rp 1.500.000,50");
        assert_eq!(money(123_456, "CAD"), "CAD 1,234.56");
        assert_eq!(money(5, "USD"), "USD 0.05");
        assert_eq!(decimal(150_000_000), "1500000.00");
        assert_eq!(csv_cell("=HYPERLINK(1)"), "'=HYPERLINK(1)");
        assert_eq!(csv_cell("Yayasan, \"A\""), "\"Yayasan, \"\"A\"\"\"");
        assert_eq!(year("2027-03-01"), 2027);
        assert_eq!(
            tax_amount(150, 1100, "IDR"),
            Some(0),
            "Rp 1.50 × 11 % rounds to whole rupiah"
        );
    }
}
