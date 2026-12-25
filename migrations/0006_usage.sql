-- Reserve each outbound attempt before sending, including owner probes and
-- retries. A crash may consume a reservation but cannot reset the UTC quota.
CREATE TABLE maintenance_usage (
    day TEXT PRIMARY KEY,
    requests INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    peak_context_tokens INTEGER NOT NULL DEFAULT 0
) STRICT;

-- Only fixed local error codes and scheduling data. Never retain prompts,
-- completions, provider messages, endpoint URLs or credentials here.
CREATE TABLE maintenance_provider (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    last_error TEXT,
    retry_at INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO maintenance_provider(singleton) VALUES(1);

-- Input limits belong only to an oversized anchor at a particular endpoint,
-- model and context configuration. Other jobs keep their full input budget.
CREATE TABLE maintenance_input_limits (
    memory_id TEXT NOT NULL REFERENCES background_jobs(memory_id) ON DELETE CASCADE,
    config_id TEXT NOT NULL,
    input_cap INTEGER NOT NULL CHECK(input_cap>0),
    failures INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY(memory_id,config_id)
) STRICT;

-- Reset adaptively learned limits even when the job succeeds as a neighbor
-- of another anchor. Editing the memory also gives it a new budget.
CREATE TRIGGER maintenance_limit_success AFTER UPDATE OF due_at ON background_jobs
WHEN NEW.due_at IS NULL
BEGIN
    DELETE FROM maintenance_input_limits WHERE memory_id=NEW.memory_id;
END;
CREATE TRIGGER maintenance_limit_change AFTER UPDATE OF revision,graph_version ON memories
WHEN NEW.revision!=OLD.revision OR NEW.graph_version!=OLD.graph_version
BEGIN
    DELETE FROM maintenance_input_limits WHERE memory_id=NEW.id;
END;
