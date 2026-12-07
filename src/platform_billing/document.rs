//! The commercial invoice PDF TWSI sends a tenant (ADR 0034 §4): one A4 page in the TWSI product voice, never the
//! tenant's brand. The tax invoice (Faktur Pajak) stays in finance's own tools.
use super::invoice::{money, Invoice};
use crate::services::payment_document::{Canvas, Color};

const INK: Color = Color(0.12, 0.14, 0.18);
const MUTED: Color = Color(0.42, 0.45, 0.50);
const RULE: Color = Color(0.85, 0.87, 0.90);
const ACCENT: Color = Color(0.07, 0.33, 0.55);
const DANGER: Color = Color(0.70, 0.10, 0.10);
const LEFT: f32 = 40.0;
const RIGHT: f32 = 555.0;

fn fit(v: &str, max: usize) -> String {
    if v.chars().count() <= max {
        return v.to_owned();
    }
    v.chars().take(max - 3).collect::<String>() + "..."
}
/// `1100` → `11`, `1150` → `11.5`.
pub fn percent(bp: i64) -> String {
    let s = format!("{}.{:02}", bp / 100, bp % 100);
    s.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn party(
    c: &mut Canvas,
    x: f32,
    top: f32,
    title: &str,
    name: &str,
    lines: &[String],
    tax_id: Option<&str>,
) {
    c.text(x, top, 8.0, false, MUTED, title);
    c.text(x, top + 14.0, 10.0, true, INK, &fit(name, 48));
    let mut y = top + 27.0;
    for l in lines {
        c.text(x, y, 9.0, false, INK, &fit(l, 55));
        y += 12.0;
    }
    if let Some(t) = tax_id {
        c.text(x, y, 9.0, false, MUTED, &format!("Tax ID {}", fit(t, 40)));
    }
}

pub fn render(inv: &Invoice) -> Vec<u8> {
    let mut c = Canvas::new();
    let cur = inv.currency.as_str();
    c.rect(0.0, 0.0, 595.0, 6.0, ACCENT);
    c.text(LEFT, 58.0, 22.0, true, ACCENT, "INVOICE");
    let header = [
        inv.number.clone().unwrap_or_else(|| "DRAFT".into()),
        format!("Issued {}", inv.issue_date),
        format!("Due {}", inv.due_date),
        format!("Reference {}", inv.reference.as_deref().unwrap_or("-")),
    ];
    for (i, h) in header.iter().enumerate() {
        c.text_right(
            RIGHT,
            40.0 + 13.0 * i as f32,
            if i == 0 { 11.0 } else { 9.0 },
            i == 0,
            INK,
            h,
        );
    }
    if inv.status == "void" {
        c.text(LEFT + 140.0, 58.0, 22.0, true, DANGER, "VOID");
    }

    let s = &inv.seller;
    party(
        &mut c,
        LEFT,
        110.0,
        "FROM",
        &s.legal_name,
        &s.address_lines,
        s.tax_id.as_deref(),
    );
    let b = &inv.buyer;
    party(
        &mut c,
        320.0,
        110.0,
        "BILL TO",
        &b.legal_name,
        &b.address_lines,
        b.tax_id.as_deref(),
    );

    let mut y = 205.0;
    let students = match inv.students.used {
        Some(n) => format!(
            "   Students {n} (committed {}, counted {})",
            inv.students.committed,
            inv.students.counted.map_or("-".into(), |c| c.to_string())
        ),
        None => String::new(),
    };
    c.text(
        LEFT,
        y,
        9.0,
        false,
        MUTED,
        &fit(
            &format!(
                "Period {} to {}   Plan {} ({}){students}",
                inv.period_start, inv.period_end, inv.plan.name, inv.plan.billing_period
            ),
            110,
        ),
    );

    y += 30.0;
    c.text(LEFT, y, 8.0, true, MUTED, "DESCRIPTION");
    c.text_right(350.0, y, 8.0, true, MUTED, "QTY");
    c.text_right(450.0, y, 8.0, true, MUTED, "UNIT PRICE");
    c.text_right(RIGHT, y, 8.0, true, MUTED, "AMOUNT");
    c.line(LEFT, y + 6.0, RIGHT, y + 6.0, 0.6, RULE);
    for l in &inv.lines {
        y += 18.0;
        c.text(LEFT, y, 9.5, false, INK, &fit(&l.description, 52));
        c.text_right(350.0, y, 9.5, false, INK, &l.quantity.to_string());
        c.text_right(450.0, y, 9.5, false, INK, &money(l.unit_amount, cur));
        c.text_right(RIGHT, y, 9.5, false, INK, &money(l.amount, cur));
    }
    c.line(LEFT, y + 8.0, RIGHT, y + 8.0, 0.6, RULE);

    let mut totals = vec![("Subtotal".to_owned(), inv.subtotal, false)];
    if let Some(t) = &inv.tax {
        totals.push((
            format!("{} {}%", fit(&t.code, 20), percent(t.rate_basis_points)),
            t.amount,
            false,
        ));
    }
    totals.push(("Total".into(), inv.total, true));
    if inv.credited > 0 {
        totals.push(("Credited".into(), -inv.credited, false));
    }
    if inv.paid > 0 {
        totals.push(("Paid".into(), -inv.paid, false));
    }
    totals.push(("Balance due".into(), inv.balance, true));
    for (label, amount, bold) in totals {
        y += 16.0;
        c.text_right(450.0, y, 9.5, bold, if bold { INK } else { MUTED }, &label);
        c.text_right(RIGHT, y, 9.5, bold, INK, &money(amount, cur));
    }

    y += 40.0;
    c.text(LEFT, y, 10.0, true, INK, "How to pay");
    y += 15.0;
    c.text(
        LEFT,
        y,
        9.0,
        false,
        INK,
        &format!(
            "Bank transfer in {cur}. Write the reference {} on the transfer.",
            inv.reference.as_deref().unwrap_or("-")
        ),
    );
    for l in &s.payment_instructions {
        y += 12.0;
        c.text(LEFT, y, 9.0, false, INK, &fit(l, 100));
    }
    c.line(LEFT, 790.0, RIGHT, 790.0, 0.6, RULE);
    c.text(
        LEFT,
        805.0,
        8.0,
        false,
        MUTED,
        &fit(
            &format!(
                "Amounts in {cur}. TWSI subscription invoice issued by {}.",
                s.legal_name
            ),
            120,
        ),
    );
    c.pdf()
}

#[cfg(test)]
mod tests {
    #[test]
    fn percent_drops_trailing_zeros() {
        assert_eq!(super::percent(1100), "11");
        assert_eq!(super::percent(1150), "11.5");
        assert_eq!(super::percent(5), "0.05");
        assert_eq!(super::percent(0), "0");
    }
}
