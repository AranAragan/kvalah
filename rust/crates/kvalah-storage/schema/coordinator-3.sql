create table upload_sessions(update_id text primary key, device_id text not null, chunk_bytes integer not null, expires_at integer not null);
create table upload_chunks(update_id text not null, idx integer not null, digest text not null, data blob not null, primary key(update_id,idx));
create table round_reuse(assignment_id text primary key, update_id text not null);
