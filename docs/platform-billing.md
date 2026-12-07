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
