CREATE TABLE accounts (
    id text PRIMARY KEY,
    provider text NOT NULL,
    base_url text NOT NULL,
    token bytea NOT NULL,
    webhook_secret bytea NOT NULL,
    enabled boolean NOT NULL
);

CREATE TABLE bots (
    id text PRIMARY KEY,
    name text NOT NULL,
    delivery_url text,
    format text NOT NULL,
    token_hash bytea NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    signing_secret bytea NOT NULL,
    enabled boolean NOT NULL
);

CREATE TABLE routes (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    account text NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    matcher text NOT NULL CHECK (matcher IN ('chat', 'all_groups', 'all_direct', 'account')),
    chat_id text,
    conditions jsonb NOT NULL,
    enabled boolean NOT NULL,
    CHECK ((matcher = 'chat') = (chat_id IS NOT NULL))
);

CREATE TABLE route_bots (
    route bigint NOT NULL REFERENCES routes (id) ON DELETE CASCADE,
    bot text NOT NULL REFERENCES bots (id) ON DELETE CASCADE,
    PRIMARY KEY (route, bot)
);

CREATE TABLE send_grants (
    bot text NOT NULL REFERENCES bots (id) ON DELETE CASCADE,
    account text NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    matcher text NOT NULL CHECK (matcher IN ('chat', 'all_groups', 'all_direct')),
    chat_id text,
    CHECK ((matcher = 'chat') = (chat_id IS NOT NULL))
);

CREATE UNIQUE INDEX send_grants_unique ON send_grants (bot, account, matcher, coalesce(chat_id, ''));

CREATE TABLE raw_permissions (
    bot text NOT NULL REFERENCES bots (id) ON DELETE CASCADE,
    account text NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    operation text NOT NULL,
    PRIMARY KEY (bot, account, operation)
);

CREATE TABLE lid_phones (
    account text NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    lid text NOT NULL,
    phone text NOT NULL,
    PRIMARY KEY (account, lid),
    UNIQUE (account, phone)
);

CREATE TABLE delivery_log (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    bot text NOT NULL,
    delivery_id text NOT NULL,
    account text NOT NULL,
    chat_id text,
    event_kind text NOT NULL,
    status text NOT NULL,
    attempts integer NOT NULL,
    latency_ms bigint NOT NULL,
    error_class text,
    logged_at timestamptz NOT NULL
);

CREATE INDEX delivery_log_logged_at ON delivery_log (logged_at);

CREATE INDEX delivery_log_bot_logged_at ON delivery_log (bot, logged_at DESC);

CREATE TABLE unmatched_events (
    account text NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    chat_id text NOT NULL,
    last_seen timestamptz NOT NULL,
    count bigint NOT NULL,
    PRIMARY KEY (account, chat_id)
);
