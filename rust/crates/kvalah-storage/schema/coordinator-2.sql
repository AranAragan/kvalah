alter table experiments add column model_snapshot text;
alter table checkpoints rename to checkpoints_v1;
create table checkpoints(hash text not null, experiment_id text not null, round_idx integer not null, created_at integer not null, lineage text not null,
  primary key(experiment_id,round_idx));
insert into checkpoints select hash,experiment_id,round_idx,created_at,lineage from checkpoints_v1;
insert or ignore into checkpoints
  select initial_hash,id,0,coalesce(started_at,created_at),json_object('parent',null,'kind','canonical_init','seed',json_extract(config,'$.seed'))
  from experiments where initial_hash is not null;
insert or ignore into checkpoints
  select checkpoint_hash,experiment_id,idx+1,coalesce(committed_at,opened_at),json_object('parent',parent_hash,'round',idx,'attempt',attempt)
  from rounds where state='COMMITTED' and checkpoint_hash is not null;
drop table checkpoints_v1;
