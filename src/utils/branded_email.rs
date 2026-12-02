//! Parent emails carry the brand of the tenant that sends them, read from the SIS
//! tenant registry (ADR 0029 Decision 7, cached 60 s by `tenancy`).
use crate::utils::tenancy::{self, TenantError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Brand {
    /// Short name, e.g. `IIEC`.
    pub name: String,
    /// Full name, e.g. `International Islamic Education Council`.
    pub display_name: String,
    /// Absolute URL or a path the web apps serve (`/brand/…`).
    pub logo_url: Option<String>,
    /// `brand.shortName`, e.g. `TWSI`: signs lead emails. Falls back to `name` until SIS fills it.
    pub short_name: String,
    /// `brand.letterhead.lines` (at most 5, each at most 120 characters): offer letter letterhead.
    pub letterhead: Vec<String>,
    /// `brand.emailColour` (`#RRGGBB`); `None` keeps each template's own colour.
    pub email_colour: Option<String>,
}

impl Brand {
    /// From a registry record (`name`, `brand.displayName`, `brand.logoUrl`).
    pub fn from_record(record: &serde_json::Value) -> Option<Self> {
        let name = record["name"].as_str()?.trim().to_string();
        let text = |key: &str| {
            record["brand"][key]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        // Registry fields added after T1 are optional; values outside the SIS contract are ignored.
        let short_name = text("shortName")
            .filter(|v| v.chars().count() <= 32)
            .unwrap_or_else(|| name.clone());
        let letterhead = record["brand"]["letterhead"]["lines"]
            .as_array()
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(|l| l.as_str().map(str::trim))
                    .filter(|l| !l.is_empty() && l.chars().count() <= 120)
                    .take(5)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let email_colour = text("emailColour").filter(|c| {
            c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|d| d.is_ascii_hexdigit())
        });
        (!name.is_empty()).then(|| Self {
            display_name: text("displayName").unwrap_or_else(|| name.clone()),
            logo_url: text("logoUrl"),
            short_name,
            letterhead,
            email_colour,
            name,
        })
    }

    /// The brand of a serving tenant.
    pub async fn of(tenant: &str) -> Result<Self, TenantError> {
        Self::from_record(&tenancy::current().record(tenant).await?).ok_or(TenantError::Unavailable)
    }
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// `brand.emailColour`, else the template's own colour (the registry web colours are not email colours).
pub fn colour<'a>(brand: &'a Brand, default: &'a str) -> &'a str {
    brand.email_colour.as_deref().unwrap_or(default)
}

/// The brand email with the parent dashboard button.
pub fn branded_html(brand: &Brand, body: &str, frontend: &str) -> String {
    with_link(
        brand,
        body,
        frontend,
        "Buka portal parent",
        &format!("{}/parent/dashboard", frontend.trim_end_matches('/')),
    )
}

pub fn with_link(brand: &Brand, body: &str, frontend: &str, label: &str, link: &str) -> String {
    let logo = brand
        .logo_url
        .as_deref()
        .map(|url| {
            let src = if url.starts_with("https://") || url.starts_with("http://") {
                url.to_string()
            } else {
                format!("{}{url}", frontend.trim_end_matches('/'))
            };
            format!("<img src=\"{}\" alt=\"{} — {}\" width=\"112\" style=\"display:block;margin:0 auto 24px;height:auto\">",escape(&src),escape(&brand.name),escape(&brand.display_name))
        })
        .unwrap_or_default();
    format!("<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"></head><body><div style=\"font-family:Arial,sans-serif;max-width:640px;margin:24px auto;padding:24px;background:#fff;color:{ink}\">{logo}<pre style=\"white-space:pre-wrap;font-family:Arial,sans-serif;font-size:15px;line-height:1.7\">{}</pre><p><a href=\"{}\" style=\"display:inline-block;background:{ink};color:#fff;padding:12px 20px;border-radius:6px;text-decoration:none\">{}</a></p><p style=\"border-top:1px solid #ddd;padding-top:16px;color:#687386\">{} School · Admissions</p></div></body></html>",escape(body),escape(link),escape(label),escape(&brand.name),ink=colour(brand,"#16273b"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The HTML IIEC parents received before ADR 0029, byte for byte.
    fn legacy(body: &str, frontend: &str, label: &str, link: &str) -> String {
        fn escape(value: &str) -> String {
            value
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
                .replace('\'', "&#39;")
        }
        format!("<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"></head><body><div style=\"font-family:Arial,sans-serif;max-width:640px;margin:24px auto;padding:24px;background:#fff;color:#16273b\"><img src=\"{}/brand/iiec-logo.png\" alt=\"IIEC — International Islamic Education Council\" width=\"112\" style=\"display:block;margin:0 auto 24px;height:auto\"><pre style=\"white-space:pre-wrap;font-family:Arial,sans-serif;font-size:15px;line-height:1.7\">{}</pre><p><a href=\"{}\" style=\"display:inline-block;background:#16273b;color:#fff;padding:12px 20px;border-radius:6px;text-decoration:none\">{}</a></p><p style=\"border-top:1px solid #ddd;padding-top:16px;color:#687386\">IIEC School · Admissions</p></div></body></html>",escape(frontend.trim_end_matches('/')),escape(body),escape(link),escape(label))
    }

    #[tokio::test]
    async fn tenant_001_email_is_unchanged() {
        let brand = Brand::of(tenancy::LEGACY_TENANT_ID).await.unwrap();
        let args = (
            "Halo <Ibu> & Bapak",
            "https://parent.twsi.school/",
            "Buka",
            "https://x.test/?a=1&b=2",
        );
        assert_eq!(
            with_link(&brand, args.0, args.1, args.2, args.3),
            legacy(args.0, args.1, args.2, args.3)
        );
    }

    #[tokio::test]
    async fn tenant_001_payment_email_hash_is_unchanged() {
        use sha2::{Digest, Sha256};
        let brand = Brand::of(tenancy::LEGACY_TENANT_ID).await.unwrap();
        let html = with_link(
            &brand,
            "Halo <Ibu> & Bapak",
            "https://parent.twsi.school/",
            "Buka",
            "https://x.test/?a=1&b=2",
        );
        // SHA-256 of payment's pre-ADR 0029 `with_link` output for these inputs.
        assert_eq!(
            hex::encode(Sha256::digest(html.as_bytes())),
            "2d912d13e3ace2b7e2001c9bf09902eeb0292cf912b07b975e977baaf929de35"
        );
    }

    #[test]
    fn another_tenant_gets_its_own_name_and_logo() {
        let brand = Brand::from_record(&serde_json::json!({
            "name": "Contoh", "brand": {"displayName": "Yayasan Contoh", "logoUrl": "https://cdn.contoh.id/logo.png"}
        }))
        .unwrap();
        let html = with_link(&brand, "b", "https://p.test", "l", "https://p.test/x");
        assert!(
            html.contains("src=\"https://cdn.contoh.id/logo.png\" alt=\"Contoh — Yayasan Contoh\"")
        );
        assert!(html.contains("Contoh School · Admissions"));
        assert!(!html.contains("IIEC"));
        let bare = Brand::from_record(&serde_json::json!({"name": "Bare"})).unwrap();
        assert!(!with_link(&bare, "b", "f", "l", "k").contains("<img"));
        assert_eq!(Brand::from_record(&serde_json::json!({"brand": {}})), None);
    }
}
