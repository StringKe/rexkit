CREATE TABLE IF NOT EXISTS desk_config(
    id INTEGER PRIMARY KEY CHECK(id=1),
    lead TEXT NOT NULL,
    installer TEXT,
    global_limit INTEGER NOT NULL CHECK(global_limit>0),
    project_limit INTEGER NOT NULL CHECK(project_limit>0)
);
CREATE TABLE IF NOT EXISTS desk_roles(
    name TEXT PRIMARY KEY,
    host TEXT NOT NULL DEFAULT 'local',
    session_id TEXT NOT NULL,
    block_id TEXT UNIQUE NOT NULL,
    epoch INTEGER NOT NULL DEFAULT 1,
    kind TEXT NOT NULL CHECK(kind IN ('lead','standing','temporary')),
    note TEXT NOT NULL,
    version TEXT NOT NULL,
    acknowledged TEXT,
    receipt TEXT
);
CREATE TABLE IF NOT EXISTS desk_alias(
    alias TEXT PRIMARY KEY,
    name TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS desk_transfer(
    name TEXT PRIMARY KEY,
    epoch INTEGER NOT NULL,
    host TEXT NOT NULL DEFAULT 'local',
    target TEXT UNIQUE NOT NULL,
    session_id TEXT NOT NULL,
    packet TEXT NOT NULL,
    ready TEXT,
    seen INTEGER
);
CREATE TABLE IF NOT EXISTS desk_work(
    task_id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    outcome TEXT NOT NULL,
    owner TEXT NOT NULL,
    next_owner TEXT,
    host TEXT NOT NULL DEFAULT 'local',
    state TEXT NOT NULL,
    before_pause TEXT,
    revision INTEGER NOT NULL,
    candidate TEXT NOT NULL,
    waiting TEXT,
    evidence TEXT,
    terminal TEXT NOT NULL,
    resource TEXT,
    UNIQUE(project,outcome)
);
CREATE TABLE IF NOT EXISTS desk_changes(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    at TEXT NOT NULL,
    actor TEXT NOT NULL,
    op TEXT NOT NULL,
    subject TEXT NOT NULL,
    details TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS desk_changes_subject ON desk_changes(subject,seq);
CREATE TABLE IF NOT EXISTS desk_receipts(
    actor TEXT NOT NULL,
    request_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    result TEXT NOT NULL,
    PRIMARY KEY(actor,request_id)
);
CREATE TABLE IF NOT EXISTS desk_mail(
    id INTEGER PRIMARY KEY,
    received TEXT,
    processed TEXT,
    note TEXT
);
CREATE TABLE IF NOT EXISTS desk_display(
    id INTEGER PRIMARY KEY CHECK(id=1),
    block_id TEXT NOT NULL,
    pid INTEGER NOT NULL,
    session_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS desk_effects(
    reference TEXT PRIMARY KEY,
    task_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    state TEXT NOT NULL,
    evidence TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS desk_orch_messages_insert AFTER INSERT ON orch_messages
WHEN EXISTS (SELECT 1 FROM desk_transfer)
BEGIN
    INSERT INTO desk_changes(at,actor,op,subject,details)
    VALUES(strftime('%Y-%m-%dT%H:%M:%fZ','now'),'hub','orch_messages.insert',NEW.id,'{}');
END;
CREATE TRIGGER IF NOT EXISTS desk_orch_gates_insert AFTER INSERT ON orch_gates
WHEN EXISTS (SELECT 1 FROM desk_transfer)
BEGIN
    INSERT INTO desk_changes(at,actor,op,subject,details)
    VALUES(strftime('%Y-%m-%dT%H:%M:%fZ','now'),'hub','orch_gates.insert',NEW.id,'{}');
END;
CREATE TRIGGER IF NOT EXISTS desk_orch_gates_update AFTER UPDATE ON orch_gates
WHEN EXISTS (SELECT 1 FROM desk_transfer)
BEGIN
    INSERT INTO desk_changes(at,actor,op,subject,details)
    VALUES(strftime('%Y-%m-%dT%H:%M:%fZ','now'),'hub','orch_gates.update',NEW.id,'{}');
END;
CREATE TRIGGER IF NOT EXISTS desk_orch_tasks_insert AFTER INSERT ON orch_tasks
WHEN EXISTS (SELECT 1 FROM desk_transfer)
BEGIN
    INSERT INTO desk_changes(at,actor,op,subject,details)
    VALUES(strftime('%Y-%m-%dT%H:%M:%fZ','now'),'hub','orch_tasks.insert',NEW.id,'{}');
END;
CREATE TRIGGER IF NOT EXISTS desk_orch_tasks_update AFTER UPDATE ON orch_tasks
WHEN EXISTS (SELECT 1 FROM desk_transfer)
BEGIN
    INSERT INTO desk_changes(at,actor,op,subject,details)
    VALUES(strftime('%Y-%m-%dT%H:%M:%fZ','now'),'hub','orch_tasks.update',NEW.id,'{}');
END;
