import {fail} from '../protocol/errors.mjs';

export const ADMIN_PAUSE_MS=120000;
export const terminalControl=state=>['CANCELLED','RESTART_REQUIRED'].includes(state);
const pending=state=>['PAUSE_REQUESTED','PAUSED','RESUME_REQUESTED'].includes(state);

export function createAssignmentControls(db,now){
  db.exec(`CREATE TABLE IF NOT EXISTS fusion_assignment_controls_v1 (
    id TEXT PRIMARY KEY, device TEXT NOT NULL, kind TEXT NOT NULL, state TEXT NOT NULL, revision INTEGER NOT NULL,
    hold_until INTEGER, reason TEXT, changed_at INTEGER NOT NULL
  )`);
  const read=id=>db.prepare('SELECT * FROM fusion_assignment_controls_v1 WHERE id=?').get(id)??null;
  function change(id,row,state,reason,{revision=row.revision,until=row.hold_until}={}){
    db.prepare('UPDATE fusion_assignment_controls_v1 SET state=?,revision=?,hold_until=?,reason=?,changed_at=? WHERE id=?')
      .run(state,revision,until,reason,now(),id);
    return read(id);
  }
  function inspect(id){
    const row=read(id);
    return pending(row?.state)&&row.hold_until<=now()?change(id,row,'RESTART_REQUIRED','ADMIN_PAUSE_DEADLINE'):row;
  }
  return {
    inspect,
    create(id,device,kind){
      db.prepare("INSERT INTO fusion_assignment_controls_v1 VALUES (?,?,?,'RUNNING',0,NULL,NULL,?)").run(id,device,kind,now());
    },
    command(id,device,action){
      const row=inspect(id);
      if(!row||row.device!==device)fail('NOT_OWNER','control requires the exact assignment and worker');
      const edges={pause:['RUNNING','PAUSE_REQUESTED'],resume:['PAUSED','RESUME_REQUESTED'],cancel:[null,'CANCELLED']};
      const event=Object.hasOwn(edges,action)?edges[action]:null;
      if(!event)fail('INVALID_SCHEMA','invalid assignment command');
      const [from,to]=event;
      if(row.state===to||action==='pause'&&row.state==='PAUSED')return row;
      if(terminalControl(row.state)||from&&row.state!==from)fail('INVALID_TRANSITION','assignment cannot take that control command');
      return change(id,row,to,'ADMIN_'+action.toUpperCase(),{revision:row.revision+1,until:action==='pause'?now()+ADMIN_PAUSE_MS:row.hold_until});
    },
    boundary(id,ack,admit){
      const row=inspect(id);
      if(!row||!ack||ack.revision!==row.revision)return row;
      if(row.state==='PAUSE_REQUESTED'&&ack.state==='PAUSED')return change(id,row,'PAUSED','ADMIN_PAUSE');
      if(row.state==='RESUME_REQUESTED'&&ack.state==='RUNNING'){
        const code=admit();
        if(code)return {...row,admission:code};
        return change(id,row,'RUNNING',null,{until:null});
      }
      return row;
    },
    restart(id,reason){
      const row=inspect(id);
      return row&&!terminalControl(row.state)?change(id,row,'RESTART_REQUIRED',reason,{revision:row.revision+1}):row;
    }
  };
}

export function assignmentBoundary(control,{localReady=false}={}){
  if(control?.state==='PAUSE_REQUESTED')return {revision:control.revision,state:'PAUSED'};
  if(control?.state==='RESUME_REQUESTED'&&localReady)return {revision:control.revision,state:'RUNNING'};
  return undefined;
}
