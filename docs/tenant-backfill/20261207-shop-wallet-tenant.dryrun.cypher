// ShopWallet tenant backfill — DRY RUN (read-only counts), payment-services, 2026-12-07.
// What: counts ShopWallet rows missing tenant_id and the tenant/source the apply file would give each. Writes nothing.
// Run: cypher-shell -a <bolt> -u neo4j -p <password> -f 20261207-shop-wallet-tenant.dryrun.cypher
// Expected: one row per (tenant, source); after the apply, no rows.

MATCH (w:ShopWallet) WHERE w.tenant_id IS NULL
OPTIONAL MATCH (e:ShopLedgerEntry {enrolled_student_id: w.enrolled_student_id}) WHERE e.tenant_id IS NOT NULL
WITH w, collect(DISTINCT CASE WHEN e IS NULL THEN null ELSE [e.tenant_id, e.school_id] END) AS moved
OPTIONAL MATCH (s:EnrolledStudent {student_id: w.enrolled_student_id})
WITH w, moved, collect(DISTINCT CASE WHEN s IS NULL THEN null ELSE [coalesce(s.tenant_id, 'TENANT-001'), s.school_id] END) AS enrolled
RETURN CASE WHEN size(moved) = 1 THEN moved[0][0] WHEN size(enrolled) = 1 THEN enrolled[0][0] ELSE 'TENANT-001' END AS tenant,
       CASE WHEN size(moved) = 1 THEN 'ledger' WHEN size(enrolled) = 1 THEN 'enrolled student' ELSE 'default (none or ambiguous)' END AS source,
       count(*) AS missing
ORDER BY tenant, source;
