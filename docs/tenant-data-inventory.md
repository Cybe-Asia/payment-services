# Tenant data inventory — payment-services

ADR 0035 slice 0 (export and deletion per tenant). `scripts/check-tenant-inventory.sh` fails when a Neo4j label or
Postgres table named in source has no row here. Checked against source on 2026-12-07.

- **Store:** shared Neo4j (`NEO4J_URI`, prod `neo4j.school-prod`) with SIS, Auth, Admission, Notification and OTP. No
  Postgres. Gateway keys (`DOKU_CLIENT_ID`/`DOKU_SECRET_KEY`, `XENDIT_API_KEY`/`XENDIT_WEBHOOK_TOKEN`), MinIO keys and
  `DOCUMENT_ENCRYPTION_KEYRING` are deployment env Secrets shared by every tenant, not records: never exported, nothing
  per tenant to delete.
- **Objects:** bucket `MINIO_BUCKET` (prod `ds-documents`), encrypted per object (`src/clients/minio.rs`
  `put_encrypted_document`; export reads with `get_decrypted_document`). Keys are **not tenant-prefixed**:
  `school-test/payments/{payment_id}/PPROOF-{uuid}` (admissions payment proofs, built `src/handlers/payment_handler.rs:666`,
  key held in `PaymentProof.object_key`) and `school-test/payments/{school_invoice_id}/SPROOF-{uuid}` (school invoice
  proofs, built `src/school_invoice/proof.rs:125`, key held in `SchoolInvoiceProof.object_key`). Receipt PDFs are
  rendered on request, not stored.
- **Tenant resolution:** requests resolve the tenant from the host/credential through the SIS registry
  (`src/utils/tenancy.rs` `for_public`/`for_member`/`for_staff`/`for_service`); workers loop over `worker_tenants`
  (`Tenant.status IN ['trial','active']`, or the `TENANT_ID` allow-list).

| Name | Writes here | Ownership key | Export | Delete step | Notes |
| --- | --- | --- | --- | --- | --- |
| `AdmissionsSettings` | no | `tenant_id` | — (exported by admission) | — | owner: admission-services; read for payment rules (`payment_service.rs:1720`) |
| `Application` | yes | `tenant_id` | — (exported by admission) | — | SET `status` only (`payment_service.rs:1547`); owner: admission-services, deleted there |
| `AuditEvent` | yes | `tenant_id` | yes | 11 | shared label with admission; this repo writes `action` `payment.*` (`bank_change.rs:143`, `payment_handler.rs:1016`); export/delete only `payment.*` here |
| `BankChangeRequest` | yes | `tenant_id` | yes | 11 | `bank_change.rs:140`; `payload` holds the tenant's own bank details |
| `CapitalLevyObligation` | yes | `tenant_id` | yes | 9 | also `school_id`, `student_id`, `payer_user_id` (`school_billing/repository.rs:577`) |
| `CapitalLevyPlan` | yes | `tenant_id` | yes | 10 | also `school_id` (`school_billing/repository.rs:530`) |
| `DiscountRedemption` | no | `parent: ReferenceCode via HAS_REDEMPTION` | — (exported by admission) | — | owner: admission-services |
| `DiscountRule` | no | `parent: ReferenceCode via HAS_DISCOUNT_RULE` | — (exported by admission) | — | owner: admission-services |
| `DocumentRequest` | no | `parent: Student via REQUIRES_DOCUMENT` | — (exported by admission) | — | owner: admission-services |
| `DokuWebhookReceipt` | yes | `parent: Payment via payment_id` | yes | 2 | `payment_repository.rs:333`; holds `request_id`, `payment_id`, `status` only; a receipt whose `payment_id` matches no Payment has no owner and stays (TENANT-001 by convention) |
| `EnrolledStudent` | yes | `tenant_id` | — (exported by SIS) | — | legacy enrolment-fee handoff MERGE sets `tenant_id`, `school_id` (`payment_service.rs:1591`); owner: sis-services, deleted there |
| `FeeObligation` | yes | `tenant_id` | yes | 4 | `fee_obligation_repository.rs:33`, `payment_repository.rs:185`; also `(Lead)-[:OWES]` |
| `FeeStructure` | yes | `tenant_id` | yes | 4 | also `school_id`, `(School)-[:HAS_FEE_STRUCTURE]` (`fee_structure_repository.rs:66`, seed `seed.rs:118`) |
| `Lead` | yes | `tenant_id` | — (exported by admission) | — | SET `status`/`setup_step` only (`payment_repository.rs:881`, `:1317`); owner: admission-services; missing = TENANT-001 |
| `MarketingOwner` | no | `tenant_id` | — (exported by admission) | — | owner: admission-services; read for staff auth (`utils/auth.rs:291`) |
| `Message` | yes | `tenant_id` | — (exported by admission) | — | invoice review notice in the Parent inbox, `(Lead)-[:HAS_MESSAGE]` (`school_invoice/repository.rs:547`); owner: admission-services, deleted there |
| `MonthlyFeeSelection` | yes | `tenant_id` | yes | 9 | also `school_id`, `enrolled_student_id` (`school_billing/repository.rs:366`) |
| `Offer` | yes | `tenant_id` | — (exported by admission) | — | SET `payment_status`/`invoice_creation_*` only (`payment_service.rs:2058`, `automatic_offer_invoice.rs:59`); owner: admission-services |
| `OfferAcceptance` | no | `parent: Offer via ACCEPTED_VIA` | — (exported by admission) | — | owner: admission-services |
| `OfferPaymentSlot` | yes | `tenant_id` | yes | 3 | `(Offer)-[:HAS_PAYMENT_SLOT]` (`payment_repository.rs:75`) |
| `OverseasEnrollment` | yes | `tenant_id` | yes | 9 | also `school_id`, student and payer ids, `(…)-[:JOINED]->(OverseasProgram)` (`school_billing/repository.rs:831`) |
| `OverseasProgram` | yes | `tenant_id` | yes | 10 | also `school_id` (`school_billing/repository.rs:794`) |
| `ParentLoginChallenge` | no | `none — short-lived (OTP challenge)` | no — short-lived | — | owner: otp-services; read in `contracts/sis-current-family-v1.cypher` |
| `Payment` | yes | `tenant_id` | yes | 3 | `payment_repository.rs:189`, `:565`, `:631`; `(Lead)-[:MADE_PAYMENT]`; holds gateway refs and hosted invoice URL, no keys |
| `PaymentProof` | yes | `parent: Payment via HAS_PROOF` | yes | 2 | no `tenant_id` (`payment_repository.rs:947`); `object_key` names the encrypted object (step 1); also payer name/bank/reference |
| `PaymentSettings` | yes | `tenant_id` | yes | 12 | one per tenant (`payment_settings_repository.rs:110`, `:199`): bank directory, QRIS image URL, method switches; no gateway keys |
| `PlatformBillingAudit` | yes | `tenant_id` | yes | never | subscription entries carry `tenant_id`; `plan.*` entries have none (platform) (`platform_billing/repository.rs:57`); CYBE's billing record, retention not decided |
| `PlatformCreditNote` | yes | `tenant_id` | yes | never | CYBE credit note against its invoice (`platform_billing/ledger.rs` `credit`); financial record, legal retention [user] |
| `PlatformInvoice` | yes | `tenant_id` | yes | never | CYBE's invoice to the tenant (`platform_billing/ledger.rs` `issue`); buyer billing profile snapshot; legal retention [user] |
| `PlatformNumberSequence` | yes | `none — platform` | no — product data | never | invoice/credit-note number counters per prefix and year (`platform_billing/ledger.rs` `NEXT`) |
| `PlatformPayment` | yes | `tenant_id` | yes | never | payment the operator recorded (`platform_billing/ledger.rs` `record_payment`); `proof_object` names an encrypted object `platform-billing/{tenant_id}/{invoice}/{payment}`; legal retention [user] |
| `PlatformPlan` | yes | `none — platform` | no — product data | never | CYBE price plans (`platform_billing/repository.rs:53`) |
| `PlatformSeller` | yes | `none — platform` | no — product data | never | TWSI's own seller details (`platform_billing/ledger.rs` `put_seller`) |
| `PlatformSubscription` | yes | `tenant_id` | yes | never | CYBE's subscription of the tenant (`platform_billing/repository.rs:53`); retention vs deletion not decided |
| `PromotionCode` | no | `tenant_id` | — (exported by admission) | — | owner: admission-services |
| `PromotionRule` | no | `parent: ReferenceCode via HAS_PROMOTION_RULE` | — (exported by admission) | — | owner: admission-services |
| `ReferenceCode` | no | `tenant_id` | — (exported by admission) | — | owner: admission-services |
| `School` | yes | `tenant_id` | — (exported by SIS) | — | bootstrap seed MERGE for a single-tenant deployment only (`seed.rs:89`); owner: sis-services |
| `SchoolBillingAudit` | yes | `parent: SchoolFeePlan, MonthlyFeeSelection, CapitalLevyPlan, CapitalLevyObligation, OverseasProgram, OverseasEnrollment via ref_id` | yes | 8 | no `tenant_id`; `subject` names the parent label (`school_billing/repository.rs:302`–`:831`) |
| `SchoolBillingLine` | yes | `tenant_id` | yes | 6 | also `school_id`, `(SchoolInvoice)-[:BILLED_AS]` (`school_invoice/repository.rs:362`) |
| `SchoolBillingPayee` | yes | `tenant_id` | yes | 10 | also `school_id`; per-school bank mapping (`school_invoice/payee.rs:72`) |
| `SchoolFeePlan` | yes | `tenant_id` | yes | 10 | also `school_id` (`school_billing/repository.rs:302`) |
| `SchoolInvoice` | yes | `tenant_id` | yes | 6 | also `school_id`, student and payer ids (`school_invoice/repository.rs:366`) |
| `SchoolInvoiceAudit` | yes | `parent: SchoolInvoice via invoice_id` | yes | 5 | `issued` and `payee_configured` rows also carry `tenant_id`/`school_id` (payee rows have no `invoice_id`); select by either |
| `SchoolInvoiceCheckout` | yes | `parent: SchoolInvoice via PAID_ONLINE_VIA` | yes | 5 | also `invoice_id` (`school_billing/checkout.rs:154`) |
| `SchoolInvoiceProof` | yes | `parent: SchoolInvoice via HAS_PROOF` | yes | 5 | also `invoice_id`; `object_key` names the encrypted object (step 1) (`school_invoice/repository.rs:521`) |
| `SchoolInvoiceSettlement` | yes | `parent: SchoolInvoice via invoice_id` | yes | 5 | no relationship (`school_billing/checkout.rs:254`, `school_invoice/repository.rs:547`) |
| `Section` | no | `tenant_id` | — (exported by SIS) | — | owner: sis-services |
| `ShopLedgerEntry` | yes | `tenant_id` | yes | 7 | also `school_id`, `enrolled_student_id` (`shop/mod.rs:101`) |
| `ShopWallet` | yes | `tenant_id` | yes | 7 | also `school_id`; lock node, no data, set from the first movement (`shop/mod.rs`); wallet reads take the caller's tenant; older rows by backfill `docs/tenant-backfill/20261207-shop-wallet-tenant` |
| `StaffMember` | no | `tenantIds (list)` | — (exported by auth) | — | owner: auth-services; empty list = TENANT-001 |
| `StaffProfile` | no | `parent: User via STAFF_PROFILE` | — (exported by auth) | — | owner: auth-services / admission-services (legacy) |
| `Student` | yes | `parent: Lead via HAS_STUDENT` | — (exported by admission) | — | SET `applicantStatus` only (`payment_service.rs:1602`, `:1626`); owner: admission-services |
| `Tenant` | yes | `tenant_id` | — (exported by SIS) | — | bootstrap seed MERGE for a single-tenant deployment only (`seed.rs:28`); owner: sis-services |
| `User` | no | `tenantId` | — (exported by auth) | — | owner: auth-services; Parent `tenantId`, missing = TENANT-001 |

## Delete order
1. Objects: every `PaymentProof.object_key` of planned Payments and `SchoolInvoiceProof.object_key` of planned
   SchoolInvoices (keys from the records, never a prefix scan of `school-test/payments/`).
2. `PaymentProof`, `DokuWebhookReceipt` (by planned `payment_id`).
3. `OfferPaymentSlot`, `Payment`.
4. `FeeObligation`, `FeeStructure`.
5. `SchoolInvoiceProof`, `SchoolInvoiceCheckout`, `SchoolInvoiceSettlement`, `SchoolInvoiceAudit`.
6. `SchoolBillingLine`, `SchoolInvoice`.
7. `ShopLedgerEntry`, `ShopWallet`.
8. `SchoolBillingAudit` (by planned `ref_id`).
9. `OverseasEnrollment`, `MonthlyFeeSelection`, `CapitalLevyObligation`.
10. `OverseasProgram`, `CapitalLevyPlan`, `SchoolFeePlan`, `SchoolBillingPayee`.
11. `BankChangeRequest`, `AuditEvent` (`action STARTS WITH 'payment.'`).
12. `PaymentSettings`.

## Dynamic labels
- `src/platform_billing/repository.rs` `MERGE (n:{label} …)` writes `PlatformPlan`, `PlatformSubscription` and `PlatformSeller`.
- Schema loops `FOR (n:{label})` (constraints only, no records): `src/school_billing/repository.rs:41`,
  `src/school_invoice/repository.rs:125`, `src/shop/mod.rs:36`, `src/platform_billing/repository.rs:30`.
All their labels also appear literally in source and have rows above.

## Gaps

None open. `ShopWallet` closed 2026-12-07 (branch `fix/tenant-ownership-gaps-20261207`): the wallet MERGE sets
`tenant_id`/`school_id` (a keyless wallet takes the caller's on its next movement; a wallet of another tenant moves
nothing), balance and entry reads are tenant-scoped (missing `tenant_id` = TENANT-001), and older wallets are filled by
`docs/tenant-backfill/20261207-shop-wallet-tenant.{dryrun,apply}.cypher` (prepared, not run). The internal route
`GET /internal/shop/wallets/:enrolled` already takes the tenant from `X-Tenant-Id`; its path is unchanged. Two-tenant
test: `payment_handler::tenant_isolation::shop_wallets_stay_in_their_tenant`.
