// ShopWallet tenant backfill — payment-services, 2026-12-07 (ADR 0035 §3–4: positive ownership only).
// What: sets tenant_id/school_id on ShopWallet rows written before the fix (MERGE on enrolled_student_id only).
//   Source, first that resolves: the wallet's own ShopLedgerEntry rows (they carry tenantId/schoolId) when they name
//   exactly one tenant/school pair; else SIS's EnrolledStudent {student_id} of the wallet; else TENANT-001.
// Additive and idempotent: touches only wallets WHERE tenant_id IS NULL; nothing is deleted. A wallet also takes
// the caller's tenant on its next movement (src/shop/mod.rs), so this only fills wallets nobody has used since.
// Run (after the release; safe to re-run): run the .dryrun.cypher first, then
//   cypher-shell -a <bolt> -u neo4j -p <password> -f 20261207-shop-wallet-tenant.apply.cypher
// Expected effect: the dry run's "missing" count becomes 0; no other property changes.

MATCH (w:ShopWallet) WHERE w.tenant_id IS NULL
OPTIONAL MATCH (e:ShopLedgerEntry {enrolled_student_id: w.enrolled_student_id}) WHERE e.tenant_id IS NOT NULL
WITH w, collect(DISTINCT CASE WHEN e IS NULL THEN null ELSE [e.tenant_id, e.school_id] END) AS moved
OPTIONAL MATCH (s:EnrolledStudent {student_id: w.enrolled_student_id})
WITH w, moved, collect(DISTINCT CASE WHEN s IS NULL THEN null ELSE [coalesce(s.tenant_id, 'TENANT-001'), s.school_id] END) AS enrolled
WITH w, CASE WHEN size(moved) = 1 THEN moved[0] WHEN size(enrolled) = 1 THEN enrolled[0] ELSE ['TENANT-001', null] END AS owner
SET w.tenant_id = owner[0], w.school_id = coalesce(w.school_id, owner[1]);
