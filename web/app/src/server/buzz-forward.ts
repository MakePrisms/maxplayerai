import { HEARTBEAT } from "../model/kinds.js";
import { finalizeEvent, verifyEvent, type Event } from "nostr-tools/pure";
import { acceptsBuzz } from "../model/buzz.js";
import { wrapForSeller } from "../site/buzz-invite.js";

const relay = "wss://relay.maxplayer.ai";
const reply = (status:number, id?:string) => Response.json(id ? {id} : {ok:false},
  {status,headers:{"Cache-Control":"no-store"}});
type Options = {
  secret?:string;
  allow:(seller:string)=>Promise<boolean>;
  connect?:()=>WebSocket;
};

// Never authenticate a caller-supplied EVENT. Create our own fixed-domain
// envelope around opaque ciphertext. Only the Buzz decoder opens its payload.
export function forwardEnvelope(packet:Event, now:number) {
  const seller=packet.tags[0]![1]!;
  return wrapForSeller(seller,JSON.stringify({type:"maxplayer.buzz.forward.v1",packet}),now);
}

export async function forward(request:Request, options:Options):Promise<Response>{
  if (request.method!=="POST") return reply(405);
  const origin=request.headers.get("origin");
  if (!origin || !["https://maxplayer.ai","https://www.maxplayer.ai"].includes(origin)
      || new URL(request.url).origin!==origin) return reply(403);
  if (request.headers.get("content-type")!=="application/json") return reply(415);
  if (!options.secret || !/^[0-9a-f]{64}$/.test(options.secret)) return reply(503);
  // Only a shortcut: the platform may leave it out, and the text itself is measured below.
  if (Number(request.headers.get("content-length"))>4096) return reply(413);
  let packet:Event;
  const now=Math.floor(Date.now()/1000);
  try {
    const raw=await request.text();
    if (raw.length>4096) return reply(413);
    packet=JSON.parse(raw);
    const seller=packet.tags?.[0]?.[1];
    if (packet.kind!==1059 || !seller || typeof seller!=="string" || !/^[a-f0-9]{64}$/.test(seller)
        || JSON.stringify(packet.tags)!==JSON.stringify([["p",seller]])
        || Object.keys(packet).sort().join(",")!=="content,created_at,id,kind,pubkey,sig,tags"
        || !Number.isSafeInteger(packet.created_at) || packet.created_at<now-300 || packet.created_at>now+30
        || typeof packet.content!=="string" || !/^A[g-v][A-Za-z0-9+/]{1000,3200}={0,2}$/.test(packet.content)
        || !verifyEvent(packet)) return reply(400);
  } catch {return reply(400)}
  try {
    if (!await options.allow(packet.tags[0]![1]!)) return reply(429);
    if (request.signal.aborted) return reply(503);
    const envelope=forwardEnvelope(packet,now);
    const secret=Buffer.from(options.secret,"hex");
    try {
      await deliver(envelope,packet.tags[0]![1]!,secret,request.signal,options.connect);
    } finally { secret.fill(0); }
    return reply(202,packet.id);
  } catch {return reply(503)}
}

function deliver(event:Event, seller:string, secret:Uint8Array, signal:AbortSignal,
  connect=()=>new WebSocket(relay)):Promise<void>{
  return new Promise((resolve,reject)=>{
    if(signal.aborted) return reject();
    const ws=connect();
    let authId:string|undefined, reading=false, sent=false, ended=false;
    const subscription="current-buzz-seat";
    const beats:Event[]=[];
    const fail=()=>finish(false);
    function finish(ok:boolean){
      if(ended)return;
      ended=true;
      clearTimeout(timer);
      signal.removeEventListener("abort",fail);
      try {ws.close()} catch { /* already closed */ }
      if(ok)resolve();else reject();
    }
    const timer=setTimeout(fail,10000);
    signal.addEventListener("abort",fail,{once:true});
    ws.onerror=ws.onclose=fail;
    ws.onmessage=({data})=>{
      if(ended)return;
      try{
        if(typeof data!=="string" || data.length>65536)return fail();
        const frame:unknown=JSON.parse(data);
        if(!Array.isArray(frame))return fail();
        if(frame[0]==="AUTH"){
          if(authId || typeof frame[1]!=="string" || !frame[1] || frame[1].length>4096)return fail();
          const auth=finalizeEvent({kind:22242,created_at:Math.floor(Date.now()/1000),
            tags:[["relay",relay],["challenge",frame[1]]],content:""},secret);
          authId=auth.id;
          ws.send(JSON.stringify(["AUTH",auth]));
        }else if(frame[0]==="OK" && !reading && !sent && authId && frame[1]===authId){
          if(frame[2]!==true)return fail();
          reading=true;
          ws.send(JSON.stringify(["REQ",subscription,{authors:[seller],kinds:[HEARTBEAT],"#d":["maxplayer-seller"],limit:1}]));
        }else if(reading && frame[1]===subscription && frame[0]==="EVENT"){
          if(beats.length>=8 || !frame[2] || typeof frame[2]!=="object")return fail();
          const beat=frame[2] as Event;
          if(beat.pubkey!==seller || beat.kind!==HEARTBEAT || typeof beat.id!=="string"
            || !Number.isSafeInteger(beat.created_at) || !Array.isArray(beat.tags)
            || beat.tags.find(t=>t?.[0]==="d")?.[1]!=="maxplayer-seller" || !verifyEvent(beat))return fail();
          beats.push(beat);
        }else if(reading && frame[1]===subscription && frame[0]==="CLOSED"){
          return fail();
        }else if(reading && frame[1]===subscription && frame[0]==="EOSE"){
          if(!acceptsBuzz(beats,seller,Math.floor(Date.now()/1000)))return fail();
          reading=false;
          ws.send(JSON.stringify(["CLOSE",subscription]));
          sent=true;
          ws.send(JSON.stringify(["EVENT",event]));
        }else if(frame[0]==="OK" && sent && frame[1]===event.id)finish(frame[2]===true);
      }catch{fail()}
    };
  });
}
