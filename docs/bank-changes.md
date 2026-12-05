# Bank changes need a second Owner (ADR 0029 Decision 12)

Changing where money goes is the classic payment-redirection fraud, so one Owner can only *request* it. Another
Owner of the same tenant approves or rejects; nothing takes effect before approval. Code: `src/bank_change.rs`.

## What needs approval

| Call | Needs approval when | Otherwise |
| --- | --- | --- |
| `PUT /api/v1/payments/admin/methods` | it changes a manual bank account's id, bank, holder or number, adds or removes one, changes the legacy `bankName`/`bankAccountName`/`bankAccountNumber`, or `qrisImageUrl` | saves at once (`200`, as before): instructions, labels, on/off switches |
| `POST /api/v1/payments/admin/school-invoices/payee` | always (the school's account mapping) | — |

Either answers **`202`** with the pending request, and saves nothing:
`{"responseCode":202,"responseMessage":"pending_approval","data": BankChange}` (payee: `{"data": BankChange}`).

## Routes (Owner only, tenant of the staff session; open whatever the tenant's modules)

- `GET /api/v1/payments/admin/bank-changes` → `data: {ownerCount, requests: BankChange[]}`, newest 50.
- `POST /api/v1/payments/admin/bank-changes/{id}/approve` → `200 data: BankChange`, applied as the approving Owner.
  Refusals (`responseError`): `403 own_request`, `403 Admin access required`, `404` (unknown or another tenant's),
  `409 not_pending`, `409 stale_request` (the settings or mapping changed since the request; it is marked `stale`).
- `POST /api/v1/payments/admin/bank-changes/{id}/reject` body `{"reason"?: string ≤ 500}` → `200 data: BankChange`.
  Any Owner, the requester included (a withdrawal).

```ts
type BankChange = {
  id: string; kind: "payment_settings" | "school_payee";
  status: "pending" | "approved" | "rejected" | "stale";
  requestedBy: string; requestedAt: string; decidedBy: string | null; decidedAt: string | null; reason: string | null;
  canApprove: boolean;   // caller is not the requester and the request is pending
  summary: { before: ManualBankAccount[]; after: ManualBankAccount[]; qrisImageChanged: boolean }   // payment_settings
         | { schoolId: string; bankAccountId: string; bank: ManualBankAccount };                    // school_payee
};
```

## Rules

- Graph: `(:BankChangeRequest {id, tenant_id, kind, status, payload, base, summary, requested_by, requested_at,
  decided_by, decided_at, reason})`. `base` is the settings as they were when requested (without `updatedBy/At`); an
  approval compares it with the current settings, so a request never overwrites a later save.
- The claim (`pending → approved`) is one conditional write that also refuses the requester, so two Owners
  approving at once apply it once. A failed apply puts it back to `pending`.
- Audit: `AuditEvent {tenant_id, action: payment.bank_change.requested|approved|rejected|stale, target_type:
  'bank_change', target_id}` in the same statement as each state change.
- `ownerCount`: active tenant-wide Owners (`StaffMember`, no `schoolIds`; no `tenantIds` = TENANT-001). Legacy
  `ADMIN_EMAILS` accounts are not counted. With one Owner the request waits until CYBE adds a second Owner; there is
  no self-approval and no bypass.
- Step-up (Staff SSO sign-in within 10 minutes) waits for MFA: `step_up_satisfied()` is called on request and
  approval and passes today.

## Tests

`bank_change::tests` (destination rule, snapshot) and the graph test
`a_bank_change_needs_another_owner_of_the_same_tenant` (`ADMISSIONS_TEST_NEO4J_URI`, `_USER`, `_PASSWORD`; two Owners
of one tenant and one of another). The school-payee path is covered by unit checks only: it needs the typed staff
credential that `payee::configure` requires.
