   SELECT r.created_at,r.provider,r.instanceId,r.model,r.dispatch_origin,r.tokens,r.cache_tokens,t.project_id
FROM token_delta_rows r LEFT JOIN projection_threads t ON t.thread_id=r.thread_id
WHERE r.tokens>0 AND (?1 IS NULL OR (t.thread_id IS NOT NULL AND r.created_at>=?1 AND r.created_at<?2))
UNION ALL
SELECT d.created_at,COALESCE(d.provider,'unknown'),COALESCE(d.provider_instance_id,d.provider,'unknown'),
       COALESCE(d.model,'unknown'),'user',d.tokens,0,dt.project_id
FROM profile_stats_deleted_tokens d LEFT JOIN profile_stats_deleted_threads dt ON dt.thread_id=d.thread_id
WHERE d.tokens>0 AND (COALESCE(d.provider,'unknown')!='claudeAgent' OR d.token_accounting_version=1)
AND (?1 IS NULL OR (d.created_at>=?1 AND d.created_at<?2))
