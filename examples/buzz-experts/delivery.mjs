// Seller-side pilot helper. Only call after verifying the signed relay event,
// workflow owner, DM participants, source channel and current route policy.
// Single operator, one shared private journal per seller across restarts.
import {mkdir,open,readFile,rename} from 'node:fs/promises';
import {join,resolve} from 'node:path';
import {createHash,randomUUID} from 'node:crypto';

async function flush(dir) {
  const fd=await open(dir,'r');
  try{await fd.sync()}finally{await fd.close()}
}
async function persist(dir,name,value){
  const tmp=join(dir,name+'.'+randomUUID()+'.new');
  const fd=await open(tmp,'wx',0o600);
  try{await fd.writeFile(value);await fd.sync()}finally{await fd.close()}
  await rename(tmp,join(dir,name));
  await flush(dir);
}
// Run exactly one listener process per journal. Coalesce concurrent retries.
const active=new Map();
export async function deliver(input){
  const {root,source}=input;
  const {relay,channel,event,seller}=source;
  const fields=[relay,channel,event,seller];
  if(!fields.every(x=>typeof x==='string'&&x.length))throw Error('Missing route');
  const key=createHash('sha256').update(JSON.stringify(fields)).digest('hex');
  const dir=resolve(root,key);
  if(active.has(dir))return active.get(dir);
  const task=attempt(input,dir,key);
  active.set(dir,task);
  try{return await task}finally{active.delete(dir)}
}
async function attempt({root,source,execute,verify,publish,report,fallback},dir,key){
  let acquired=false;
  try{await mkdir(dir,{mode:0o700});acquired=true}
  catch(err){if(err.code!=='EEXIST')throw err}
  if(acquired){
    await flush(root);
    // Never repeat ambiguous compute. A crash before persistence requires
    // reconciliation against the buyer's job record, not another offer.
    const signed=await execute();
    await verify(signed,source);
    await persist(dir,'signed',signed);
  }
  let signed;
  try{signed=await readFile(join(dir,'signed'),'utf8')}
  catch(err){if(err.code==='ENOENT')return 'reconcile';throw err}
  let id=await verify(signed,source);
  if(!/^[0-9a-f]{64}$/.test(id))throw Error('Invalid verified ID');
  try{if(await readFile(join(dir,'ack'),'utf8')===id)return 'confirmed'}
  catch(err){if(err.code!=='ENOENT')throw err}
  for(let n=1;n<=2;n++){
    let ack;
    try{ack=await publish(signed)}
    catch(err){
      // Only retry known transport failures, never explicit rejections.
      const reason=['ECONNRESET','ETIMEDOUT','UND_ERR_SOCKET'].includes(err.cause?.code)
        ?err.cause.code:err.name==='TimeoutError'?'timeout':'unknown';
      report({key,attempt:n,reason});
      if(reason==='unknown'||n===2)throw err;
      continue;
    }
    // Only a definitive pre-storage rejection on a fresh first publish
    // permits changing destination. Never switch on replay or timeout.
    if(acquired && n===1 && fallback && ack?.ancestryMismatch===true && ack.accepted===false){
      signed=await fallback(signed);
      id=await verify(signed,source);
      if(!/^[0-9a-f]{64}$/.test(id))throw Error('Invalid fallback ID');
      await persist(dir,'signed',signed);
      report({key,attempt:n,reason:'thread mismatch'});
      continue;
    }
    if(!ack?.accepted||ack.event_id!==id){
      report({key,attempt:n,reason:'unconfirmed'});
      throw Error('No matching acknowledgment');
    }
    await persist(dir,'ack',id);
    return 'confirmed';
  }
}
