-- 配置快照：每次配置变更（或回滚）落一条，供管理面「退回去」
--
-- revision 与 settings.config_revision 同源：快照记录的是「这次变更之后」的完整状态，
-- 所以按 revision 取快照就是按「第几次变更」取。回滚本身也会产生一条新 revision，
-- 因此「回滚的回滚」天然可用。
CREATE TABLE config_snapshots (
    revision    INTEGER PRIMARY KEY,
    actor       TEXT NOT NULL,
    reason      TEXT NOT NULL DEFAULT '',
    bundle_json TEXT NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE INDEX idx_config_snapshots_created ON config_snapshots(created_at);
