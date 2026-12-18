// Seller-side pilot helper. Only call after verifying the signed relay event,
// workflow owner, DM participants, source channel and current route policy.
// Single operator, one shared private journal per seller across restarts.
import {mkdir,open,readFile,rename} from 'node:fs/promises';
import {join} from 'node:path';
import {createHash} from 'node:crypto';

async function flush(dir) {
  const fd=await open(dir,'r');
  try{await fd.sync()}finally{await fd.close()}
}
async function persist(dir,name,value){
  const fd=await open(join(dir,name+'.new'),'wx',0o600);
  try{await fd.writeFile(value);await fd.sync()}finally{await fd.close()}
  await rename(join(dir,name+'.new'),join(dir,name));
  await flush(dir);
}
export async function deliver({root,source,execute,verify,publish,report}){
  const {relay,channel,event,seller}=source;
  const fields=[relay,channel,event,seller];
  if(!fields.every(x=>typeof x==='string'&&x.length))throw Error('Missing route');
  const key=createHash('sha256').update(JSON.stringify(fields)).digest('hex');
  const dir=join(root,key);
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
  const id=await verify(signed,source);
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
    if(!ack?.accepted||ack.event_id!==id){
      report({key,attempt:n,reason:'unconfirmed'});
      throw Error('No matching acknowledgment');
    }
    await persist(dir,'ack',id);
    return 'confirmed';
  }
}
