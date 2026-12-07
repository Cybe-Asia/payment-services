# Platform billing (ADR 0034), slice B1: plans and subscriptions

TWSI's subscription records for its tenants. Not school fees. Called only by the Platform Console BFF.

## Authentication

- `X-Internal-Token: PLATFORM_BILLING_TOKEN` (at least 32 characters, constant-time compare). Unset → `503`
  `PLATFORM_BILLING_UNAVAILABLE`; wrong or missing → `401 UNAUTHORIZED`.
- Writes need `X-Platform-Actor` (operator email or staff member id, 1–200 characters); missing → `400 INVALID_INPUT`.
- The routes are outside the tenant module guard (a tenant is billed whatever its modules) and must not be exposed on
  a public ingress.

Answers: success `{"data": …}`; failure `{"error": {"code": "<CODE>", …}}` (the internal-route style of `shop`).

## Module keys

`admissions`, `school_billing`, `shop`, `messaging`, `learning`, `live_class`, `ai_assistant`, `student_check_in`
(the SIS registry list, `sis-services/docs/TENANT_REGISTRY.md`). Any other key → `400 INVALID_INPUT`.

## Money

Integers in ISO 4217 minor units (`IDR` exponent 2, so Rp 1.500.000 = `150000000`; `CAD`/`USD` exponent 2).
Currencies: `IDR`, `CAD`, `USD`. No conversion anywhere.

## Plans

```ts
type Plan = {
  planId: string;                        // [a-z][a-z0-9-]{1,39}: also a registry `plan` key
  name: string;                          // 1–80
  modules: string[];                     // 1–8 distinct module keys, sorted; never empty (ADR 0034 §1)
  pricingBasis: "per_student" | "per_school";
  billingPeriod: "annual" | "term" | "monthly";
  prices: {
    currency: "IDR" | "CAD" | "USD";
    perStudent: number | null;           // minor units; required (> 0) for per_student, null for per_school
    perSchool: number | null;            // minor units; required (> 0) for per_school, optional platform fee for per_student
  }[];                                   // 1–3, one per currency
  active: boolean;                       // inactive plans stay readable; a subscription cannot newly choose one
  version: number;
  updatedAt: string;                     // RFC 3339
  updatedBy: string;
};
```

- `GET /api/v1/payments/platform/billing/plans` → `{"data": {"items": Plan[]}}` (all plans, by `planId`).
- `PUT /api/v1/payments/platform/billing/plans/{planId}` body
  `{expectedVersion, name, modules, pricingBasis, billingPeriod, prices, active}` → `{"data": Plan}`.
  `expectedVersion` 0 creates; otherwise it must equal the stored version (`409 VERSION_CONFLICT` with `version`).
  A price change applies to later invoices only; nothing is invoiced in B1.

## Subscriptions

```ts
type Subscription = {
  tenantId: string;                      // registry id
  kind: "billed" | "internal";           // internal: TENANT-001, no invoices, every module
  planId: string | null;                 // required for billed, null for internal
  addOns: string[];                      // module keys not in the plan; [] for internal
  effectiveModules: string[];            // billed: sorted plan.modules ∪ addOns; internal: [] (= every module)
  currency: "IDR" | "CAD" | "USD" | null;// required for billed; the plan must price it
  committedStudents: number;             // 0–100000; 0 for per_school or internal
  termStart: string | null;              // YYYY-MM-DD, required for billed, null for internal
  termEnd: string | null;                // YYYY-MM-DD, after termStart; required for billed, null for internal
  trialEndsAt: string | null;            // YYYY-MM-DD, required while status is trialing
  status: "trialing" | "active";         // B3 adds past_due, suspended, cancelled
  billingProfile: {
    legalName: string;                   // 1–160
    addressLines: string[];              // 0–4 lines of ≤ 120
    taxId: string | null;                // ≤ 40
    emails: string[];                    // 1–5 billing contacts
  } | null;                              // required for billed, null for internal
  version: number;
  updatedAt: string;
  updatedBy: string;
};
```

- `GET /api/v1/payments/platform/billing/subscriptions` → `{"data": {"items": Subscription[]}}` (every tenant with a
  subscription; a handful).
- `GET /api/v1/payments/platform/billing/subscriptions/{tenantId}` → `{"data": Subscription}` or
  `404 SUBSCRIPTION_NOT_FOUND`.
- `PUT /api/v1/payments/platform/billing/subscriptions/{tenantId}` body = the `Subscription` fields without
  `tenantId`, `effectiveModules`, `updatedAt`, `updatedBy`, `version`, plus `expectedVersion` → `{"data": Subscription}`.
  Refusals: `400 INVALID_INPUT`, `404 PLAN_NOT_FOUND`, `409 PLAN_INACTIVE` (a newly chosen plan is inactive),
  `409 CURRENCY_NOT_PRICED`, `409 VERSION_CONFLICT`.
- `GET /api/v1/payments/platform/billing/subscriptions/{tenantId}/audit` → `{"data": {"items": Audit[]}}`, newest
  first, at most 50.

```ts
type Audit = {
  id: string;
  tenantId: string | null;               // null for plan changes
  action: "plan.created" | "plan.updated" | "subscription.created" | "subscription.updated";
  targetId: string;                      // planId or tenantId
  before: unknown | null;                // the record before (JSON), null on create
  after: unknown;                        // the record after
  actor: string;
  at: string;
};
```

Plan audit entries are listed with `GET …/plans` consumers' own reads; the per-tenant audit lists only that tenant's
subscription entries.

## Registry

payment-services never writes the SIS registry. The Console compares `effectiveModules` and `planId` with the
registry's `entitlements` and `plan` ("differs from plan") and applies them with the existing SIS platform PUT,
which audits `entitlements.changed` with the operator.

## TENANT-001

`init` creates the `internal` subscription for TENANT-001 once (version 1, actor `system`), so IIEC keeps
`entitlements: []`.

## Storage

`(:PlatformPlan {plan_id, …})`, `(:PlatformSubscription {tenant_id, …})`, `(:PlatformBillingAudit {id, tenant_id,
action, target_id, before, after, actor, at})`; unique constraints on `plan_id`, `tenant_id`, audit `id`.

# Slice B2: seller, invoices, payments, credit notes, export

Same authentication as B1 (`X-Internal-Token`, `X-Platform-Actor` on every write). Refusal codes added in B2:
`SELLER_NOT_SET`, `PAYMENT_INSTRUCTIONS_MISSING`, `NOT_BILLED`, `INVOICE_NOT_FOUND`, `INVOICE_VOID`,
`INVOICE_HAS_PAYMENTS`, `PERIOD_ALREADY_INVOICED`, `AMOUNT_EXCEEDS_BALANCE`, `NO_ALLOWED_RECIPIENT`, `EMAIL_UNAVAILABLE` (503),
`PROOF_STORAGE_UNAVAILABLE` (503), `PROOF_NOT_FOUND`.

Money formatting on documents: every currency has exponent 2. IDR shows whole rupiah (`Rp 1.500.000`, cents only
when not zero), CAD/USD show two decimals (`CAD 1,234.56`). The CSV writes `1500000.00` for every currency.

## Seller (TWSI's own details, entered by the operator)

```ts
type Seller = {
  legalName: string;                     // 1–160
  addressLines: string[];                // 0–4 lines of ≤ 120
  taxId: string | null;                  // ≤ 40
  invoicePrefix: string;                 // ^[A-Z0-9][A-Z0-9/-]{0,19}$, e.g. "TWSI/INV"
  creditNotePrefix: string;              // same pattern, different from invoicePrefix, e.g. "TWSI/CN"
  paymentInstructions: {                 // 0–3, one per currency
    currency: "IDR" | "CAD" | "USD";
    lines: string[];                     // 1–6 lines of ≤ 120 (bank, account name, account number, SWIFT …)
  }[];
  version: number; updatedAt: string; updatedBy: string;
};
```

- `GET …/billing/seller` → `{"data": Seller}` or `404 SELLER_NOT_SET`.
- `PUT …/billing/seller` body `{expectedVersion, legalName, addressLines, taxId, invoicePrefix, creditNotePrefix,
  paymentInstructions}` → `{"data": Seller}`; audit `seller.created|seller.updated` (no tenant).
- Invoices copy the seller as it was at issue; a later change never alters an issued invoice.

## Invoices

Numbers are `{invoicePrefix}/{year}/{seq:06}` (`TWSI/INV/2027/000001`), the year of the issue date in Asia/Jakarta,
one gap-free sequence per prefix and year, assigned in the same statement that creates the invoice. Credit notes use
`{creditNotePrefix}/{year}/{seq:06}` the same way. Drafts are computed, never stored, and have no number.

```ts
type InvoiceInput = {
  issueKey?: string;                     // issue only (required there): ^[A-Za-z0-9-]{8,64}$, one per draft;
                                         // issuing again with the same key answers the invoice already issued
  subscriptionVersion: number;           // the subscription version the operator saw; else 409 VERSION_CONFLICT
  periodStart: string;                   // YYYY-MM-DD
  periodEnd: string;                     // YYYY-MM-DD, after periodStart (inclusive)
  dueDate: string;                       // YYYY-MM-DD, not before the issue date (today in Asia/Jakarta)
  countedStudents: number | null;        // SIS count (the Console BFF reads it); null when SIS could not count
  studentsOverride: { count: number; reason: string } | null; // per_student only; count 0–100000, reason 10–500
  tax: { code: string; rateBasisPoints: number } | null;      // code ^[A-Za-z0-9 ._%-]{1,20}$; 0–10000 (1100 = 11 %)
  extraLines: { description: string; quantity: number; unitAmount: number }[];
                                         // 0–10; description 1–200; quantity 1–100000; unitAmount 1–10^12 minor units
  duplicatePeriodReason?: string | null; // issue only: 10–500; issues although an invoice that is not void already
                                         // covers exactly this period (audited); ignored by the draft
};

type Invoice = {
  id: string | null;                     // "PINV-<uuid>"; null on a draft
  tenantId: string;
  number: string | null;                 // null on a draft
  reference: string | null;              // transfer reference "TWSI-XXXXXXXX"; null on a draft
  status: "draft" | "issued" | "partially_paid" | "paid" | "credited" | "void";
  currency: "IDR" | "CAD" | "USD";
  issueDate: string; dueDate: string; periodStart: string; periodEnd: string;
  plan: { planId: string; name: string; pricingBasis: "per_student" | "per_school"; billingPeriod: string };
  students: { committed: number; counted: number | null; used: number | null; overrideReason: string | null };
  seller: { legalName: string; addressLines: string[]; taxId: string | null; paymentInstructions: string[] };
  buyer: { legalName: string; addressLines: string[]; taxId: string | null; emails: string[] };
  lines: { description: string; quantity: number; unitAmount: number; amount: number }[];
  subtotal: number;
  tax: { code: string; rateBasisPoints: number; amount: number } | null;
  total: number;
  credited: number; paid: number; balance: number;        // balance = total − credited − paid
  issuedAt: string | null; issuedBy: string | null;
  voided: { at: string; by: string; reason: string } | null;
  emailed: { at: string; to: string[] } | null;           // the last send
  version: number;                                         // 0 on a draft; moves with every payment, credit, void, email
};
```

Lines from the plan's price in the subscription currency (one invoice = one billing period of the plan):

- `per_student`: "`{plan name}`, `{n}` students" × `perStudent`, where `n` = the override's count, else
  max(`committedStudents`, `countedStudents` ?? 0); plus "Platform fee" × 1 at `perSchool` when the plan has one.
- `per_school`: "`{plan name}`" × 1 at `perSchool`; `students.used` is null and an override is refused.
- then the extra lines (add-ons, one-off services) in the order given.
- tax = subtotal × rate / 10000, half up, to whole rupiah for IDR and to the cent otherwise.

Status: `void` once voided; else `paid` at balance 0 with a payment, `credited` at balance 0 without one,
`partially_paid` with a payment and a balance, `issued` otherwise.

- `POST …/billing/subscriptions/{tenantId}/invoice-draft` body `InvoiceInput` (no `issueKey`) → `{"data": Invoice}`
  (status `draft`). Refusals: `404 SUBSCRIPTION_NOT_FOUND`, `409 NOT_BILLED` (internal), `404 PLAN_NOT_FOUND`,
  `409 CURRENCY_NOT_PRICED`, `409 SELLER_NOT_SET`, `409 PAYMENT_INSTRUCTIONS_MISSING` (no lines for the currency),
  `409 VERSION_CONFLICT`, `400 INVALID_INPUT`.
- `POST …/billing/subscriptions/{tenantId}/invoices` body `InvoiceInput` with `issueKey` → `{"data": Invoice}`; same
  refusals, plus `409 PERIOD_ALREADY_INVOICED` `{"error": {"code", "invoices": string[]}}` (the numbers) when an
  invoice of the tenant that is not void has the same `periodStart` and `periodEnd` and no `duplicatePeriodReason`
  is given. The check runs in the issuing statement under a lock on the subscription, so two operators cannot
  both issue the period; a repeated `issueKey` still answers its invoice first. Audit `invoice.issued`, plus
  `student_count.overridden` with the reason when overridden, plus `invoice.same_period_allowed` (reason, `after`
  `{"existing": [numbers]}`) when the reason was needed. A void invoice frees its period.
- `GET …/billing/subscriptions/{tenantId}/invoices?cursor=` → `{"data": {"items": Invoice[], "nextCursor": string |
  null}}`, newest issue first, 20 per page; `cursor` is the previous answer's `nextCursor` (opaque, ≤ 200).
- `GET …/billing/invoices/{invoiceId}` → `{"data": {"invoice": Invoice, "payments": Payment[], "creditNotes":
  CreditNote[]}}` (`InvoiceDetail`), or `404 INVOICE_NOT_FOUND`.
- `GET …/billing/invoices/{invoiceId}/pdf` → `application/pdf` (a void invoice says VOID).

## Payments, credit notes, void, email

```ts
type Payment = {
  id: string;                            // "PPAY-<uuid>"
  invoiceId: string; amount: number; currency: string;
  paidOn: string;                        // YYYY-MM-DD, not after today
  bankReference: string;                 // 1–80
  proof: { fileName: string; mimeType: string; sizeBytes: number; sha256: string } | null;
  recordedAt: string; recordedBy: string;
};
type CreditNote = {
  id: string;                            // "PCN-<uuid>"
  invoiceId: string; number: string; amount: number; currency: string; reason: string;
  issuedAt: string; issuedBy: string;
};
```

- `POST …/billing/invoices/{invoiceId}/payments`, `multipart/form-data`: `expectedVersion`, `paidOn`, `amount`
  (1 … balance), `bankReference`, optional `file` (PDF, PNG, JPEG or WebP, ≤ 10 MB, stored encrypted like school
  payment evidence) → `{"data": InvoiceDetail}`. Refusals: `404 INVOICE_NOT_FOUND`, `409 INVOICE_VOID`,
  `409 AMOUNT_EXCEEDS_BALANCE`, `409 VERSION_CONFLICT`, `503 PROOF_STORAGE_UNAVAILABLE`. Audit `payment.recorded`.
- `GET …/billing/invoices/{invoiceId}/payments/{paymentId}/proof` → the file, or `404 PROOF_NOT_FOUND`.
- `POST …/billing/invoices/{invoiceId}/credit-notes` body `{expectedVersion, amount, reason}` (amount 1 … balance,
  reason 10–500) → `{"data": InvoiceDetail}`; audit `credit_note.issued`.
- `POST …/billing/invoices/{invoiceId}/void` body `{expectedVersion, reason}` → `{"data": InvoiceDetail}`; only
  without payments or credit notes (`409 INVOICE_HAS_PAYMENTS`); audit `invoice.voided`.
- `POST …/billing/invoices/{invoiceId}/email` body `{expectedVersion}` → `{"data": {"invoice": Invoice, "sentTo":
  string[], "skipped": string[]}}`: the PDF to each billing contact on the invoice through notification-services
  with the TENANT-001 (TWSI) sender. `NOTIFICATION_RECIPIENT_ALLOWLIST` decides who may receive it (`*` = everyone;
  on school-staging internal addresses only, so a sandbox school never gets a test invoice); the others are
  `skipped`. `409 NO_ALLOWED_RECIPIENT` when none is allowed, `503 EMAIL_UNAVAILABLE` when the list is unset or
  every send failed. Audit `invoice.emailed`.

No payment reversal, step-up or four-eyes in B2: a wrong payment is answered by a credit note today; reversal with
step-up comes with B3 (ADR 0034 §8).

## Subscriptions list

`GET …/billing/subscriptions` items gain `receivables: {currency, balance, openInvoices, oldestDueDate}[]`, one per
currency with open invoices (open = issued or partially paid; `[]` when nothing is open), for the tenants list.

## Export for TWSI finance

`GET …/billing/export?from=YYYY-MM-DD&to=YYYY-MM-DD` (inclusive, at most 366 days) → `text/csv; charset=utf-8`,
one row per event in the range, ordered by date: `invoice` (issue date), `credit_note`, `payment` (paid on), `void`
(void date). Columns: `date,type,document_number,invoice_number,tenant_id,buyer_legal_name,buyer_tax_id,currency,
subtotal,tax_code,tax_rate_percent,tax_amount,amount,bank_reference,period_start,period_end,actor`. Text cells that
start with `=`, `+`, `-`, `@`, tab or CR get a leading `'` (spreadsheet formula injection).

## Storage (B2)

`(:PlatformSeller {seller_id:'TWSI', record, …})`, `(:PlatformInvoice {id, tenant_id, number, issue_key, issued_at,
status, total, credited, paid, version, record, …})` with the issued content as JSON in `record`,
`(:PlatformPayment {id, tenant_id, invoice_id, record, proof_object})`, `(:PlatformCreditNote {id, tenant_id,
invoice_id, number, record})`, `(:PlatformNumberSequence {key, last})`. Unique: invoice `id`, `number`, `issue_key`,
payment `id`, credit note `id`, `number`, sequence `key`. Audit entries gain `reason`.
