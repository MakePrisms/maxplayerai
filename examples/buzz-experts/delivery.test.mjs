import test from 'node:test';
import assert from 'node:assert/strict';
import {mkdtemp,rm,readdir,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {tmpdir} from 'node:os';
import {deliver} from './delivery.mjs';

async function fixture(t){
 const root=await mkdtemp(join(tmpdir(),'route-'));
 t.after(()=>rm(root,{recursive:true,force:true}));
 const id='b'.repeat(64),published=[],errors=[];
 let jobs=0;
 return {root,source:{relay:'example.org',channel:'x',event:'e',seller:'s'},
   execute:async()=>{jobs++;return 'signed-body'},
   verify:async body=>{assert.equal(body,'signed-body');return id},
   publish:async body=>{published.push(body);if(published.length===1)throw new Error('socket',{cause:{code:'ECONNRESET'}});return {accepted:true,event_id:id}},
   report:x=>errors.push(x),published,errors,jobs:()=>jobs};
}
test('lost response replays identical signed reply, not the job',async t=>{
 const f=await fixture(t);assert.equal(await deliver(f),'confirmed');assert.equal(await deliver(f),'confirmed');
 assert.equal(f.jobs(),1);assert.deepEqual(f.published,['signed-body','signed-body']);assert.equal(f.errors[0].reason,'ECONNRESET');
});
test('concurrent duplicate never executes a second job',async t=>{
 const f=await fixture(t);assert.deepEqual(await Promise.all([deliver(f),deliver(f)]),['confirmed','confirmed']);
 assert.equal(f.jobs(),1);assert.equal(f.published.length,2);
});
test('ambiguous compute requires reconciliation, different channels do not alias',async t=>{
 const f=await fixture(t);await assert.rejects(deliver({...f,execute:async()=>{throw Error('lost')}}));
 assert.equal(await deliver(f),'reconcile');assert.equal(f.jobs(),0);
 assert.equal(await deliver({...f,source:{...f.source,channel:'other'}}),'confirmed');
});
test('wrong event ID is neither confirmed nor automatically retried',async t=>{
 const f=await fixture(t);await assert.rejects(deliver({...f,publish:async()=>({accepted:true,event_id:'wrong'})}));
 assert.equal(f.errors.length,1);assert.equal(await deliver(f),'confirmed');assert.equal(f.jobs(),1);
});
test('an interrupted ack write cannot block concurrent redelivery',async t=>{
 const f=await fixture(t);
 await assert.rejects(deliver({...f,publish:async()=>({accepted:false})}));
 const [dir]=await readdir(f.root);
 await writeFile(join(f.root,dir,'ack.new'),'partial');
 assert.deepEqual(await Promise.all([deliver(f),deliver(f)]),['confirmed','confirmed']);
 assert.equal(f.jobs(),1);assert.equal(f.published.length,2);
 assert.equal(await deliver(f),'confirmed');assert.equal(f.published.length,2);
});
