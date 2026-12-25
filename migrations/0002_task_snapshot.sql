-- Shared projection for task details and immutable event snapshots.
CREATE VIEW task_snapshot AS
SELECT t.project_id, t.id, t.display_id,
 jsonb_build_object(
 'task_id',t.display_id,'task_version',t.version,'member_id',t.member_id,'member_name',m.display_name,
 'agent',jsonb_build_object('client',t.agent_client,'model',t.agent_model),
 'feature_key',t.feature_key,'feature_title',t.feature_title,'status',t.status,
 'scope',coalesce((SELECT jsonb_agg(jsonb_build_object('type',s.scope_type,'path',s.normalized_path)
                         ORDER BY s.scope_type,s.normalized_path)
                    FROM task_scopes s WHERE s.project_id=t.project_id AND s.task_id=t.id
                    AND (s.is_active OR t.status IN ('COMPLETED','CANCELLED'))),'[]'::jsonb),
 'git',jsonb_build_object('repository',t.git_repository,'branch',t.git_branch,'commit_hash',t.commit_hash),
 'verification_level',t.verification_level,'pr_merged',t.pr_merged,
 'summary',t.summary,'changed_files',t.changed_files,'test_result',t.test_result,
 'termination_reason',t.termination_reason,'cancel_reason',t.cancel_reason,
 'started_at',t.started_at,'updated_at',t.updated_at,'last_heartbeat_at',t.last_heartbeat_at,'completed_at',t.completed_at
 ) AS task
FROM tasks t JOIN members m ON m.id=t.member_id;
