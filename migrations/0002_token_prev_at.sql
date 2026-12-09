-- M6：token 轮换宽限期需要记录「上一份凭据开始生效的时间」
-- 为空表示没有宽限期内的旧凭据（或宽限期已关闭）
ALTER TABLE clients ADD COLUMN token_prev_at INTEGER;
