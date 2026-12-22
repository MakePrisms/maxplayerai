import { acceptsBuzz } from "../src/model/buzz.js";
import assert from "node:assert/strict";
import test from "node:test";
import { finalizeEvent, generateSecretKey, getPublicKey, verifyEvent } from "nostr-tools/pure";
import { unwrapEvent, createWrap, createSeal, createRumor } from "nostr-tools/nip59";
import { community, invitePanel, sealInvite, publishInvite } from "../src/site/buzz-invite.js";
import { receiveInvite } from "../scripts/buzz-receive.js";

import { forward } from "../src/server/buzz-forward.js";
import endpoint from "../api/buzz-invite.js";

const sellerKey = generateSecretKey();
const seller = getPublicKey(sellerKey);
const otherKey = generateSecretKey();
const otherSeller = getPublicKey(otherKey);
const link = "https://trial.communities.buzz.xyz/invite/v2." + "A".repeat(43);
const now = 1750000000;
function heartbeat(at:number, extra:string[][]=[["buzz","invite-v1"]],accepting="y"){
  return finalizeEvent({kind:30340,created_at:at,content:"",tags:[
    ["d","maxplayer-seller"],["v","1"],["t","maxplayer"],["accepting",accepting],...extra]},sellerKey);
}
test("only the latest fresh signed heartbeat can advertise Buzz",()=>{
  const on=heartbeat(now);
  assert.ok(acceptsBuzz([on],seller,now));
  assert.ok(!acceptsBuzz([on],otherSeller,now));
  assert.ok(!acceptsBuzz([],seller,now));
  for(const newer of [heartbeat(now+1,[]),heartbeat(now+1,undefined,"n"),
    heartbeat(now+1,[["buzz","invite-v1"],["buzz","invite-v1"]])]){
    assert.ok(!acceptsBuzz([newer,on],seller,now));
    assert.ok(!acceptsBuzz([on,newer],seller,now));
  }
  for(const bad of [heartbeat(now-751),heartbeat(now+31),{...on,sig:"0".repeat(128)}])
    assert.ok(!acceptsBuzz([bad],seller,now));
});
test("only canonical Buzz v2 invites on a public name", () => {
  const on=(host:string)=>link.replace("trial.communities.buzz.xyz",host);
  for (const host of ["trial.communities.buzz.xyz","buzz.example.com","example.org","chat.xn--p1ai"])
    assert.equal(community(on(host)),host);
  for (const host of ["localhost","buzz.local","db.internal","10.0.0.1","[::1]","buzz.example.com:8443","Buzz.example.com","-a.example.com","a..example.com","a.".repeat(126)+"com"])
    assert.equal(community(on(host)),null,host);
  for (const bad of [link+"#x",link+"?k=v",link+"/",link.replace("https:","http:"),link.replace("trial","a@trial"),link.slice(0,-1)]) {
    assert.equal(community(bad),null);
    assert.throws(()=>sealInvite(seller,bad));
  }
});
test("round trip without relay plaintext; wrong keys, expired and replayed requests fail closed",()=>{
  const wrapped=sealInvite(seller,link,now);
  assert.equal(wrapped.kind,1059);
  assert.ok(wrapped.created_at <= now && wrapped.created_at > now - 180);
  assert.deepEqual(wrapped.tags,[["p",seller]]);
  assert.equal(verifyEvent(wrapped),true);
  assert.ok(!JSON.stringify(wrapped).includes("trial"));
  assert.throws(()=>unwrapEvent(wrapped,generateSecretKey()));
  const seen=new Set<string>();
  const open=(t:number)=>receiveInvite(JSON.stringify(wrapped),sellerKey,seen,t);
  assert.equal(open(now+900),null);
  assert.equal(open(now-120),null);
  assert.equal(receiveInvite(JSON.stringify(wrapped),otherKey,seen,now),null);
  assert.equal(receiveInvite(JSON.stringify({...wrapped,sig:"0".repeat(128)}),sellerKey,seen,now),null);
  assert.deepEqual(open(now),{link,community:"trial.communities.buzz.xyz",expires:now+900});
  assert.equal(open(now),null);
  const sk=generateSecretKey();
  const other=createRumor({kind:14,created_at:now,content:link,tags:[["p",seller]]},sk);
  assert.equal(receiveInvite(JSON.stringify(createWrap(createSeal(other,sk,seller),seller)),sellerKey,seen,now),null);
});
test("even a valid wrap cannot name a different seller in the request", () => {
  const sender = generateSecretKey();
  const rumor = createRumor({
    kind: 14, created_at: now, tags: [["p", seller]],
    content: JSON.stringify({type:"maxplayer.buzz.invite.v1", seller:otherSeller, link, expires:now+900}),
  }, sender);
  const event = createWrap(createSeal(rumor,sender,seller),seller);
  assert.equal(receiveInvite(JSON.stringify(event),sellerKey,new Set(),now),null);
});
test("a link being pasted survives a dropped connection, never a change of expert", () => {
  const part = () => ({hidden:false, value:"", disabled:false, textContent:"", dataset:{}, focus(){}}) as any;
  const parts: Record<string, any> = Object.fromEntries(["input",".buzz-send","[role=status]"].map(name => [name, part()]));
  const root = {hidden:true, querySelector:(name:string) => parts[name]} as any;
  (globalThis as any).window ??= {addEventListener(){}};
  const show = invitePanel(root);
  show(seller);
  parts.input.value = link;
  show(seller, false);
  assert.equal(parts.input.value, link);
  assert.equal(root.hidden, false);
  show(otherSeller, false);
  assert.equal(parts.input.value, "");
  assert.equal(root.hidden, true);
  show(null, false);
  assert.equal(root.hidden, true);
});
test("pre-cancelled sends never open a connection", async () => {
  const signal = AbortSignal.abort();
  await assert.rejects(publishInvite(sealInvite(seller,link,now),signal,()=>assert.fail()), /cancelled/);
});
const service=generateSecretKey();
const secret=Buffer.from(service).toString("hex");
const origin="https://www.maxplayer.ai";
function request(packet:unknown,from=origin) {
  const body=JSON.stringify(packet);
  return new Request(origin+"/api/buzz-invite",{method:"POST",
    headers:{origin:from,"content-type":"application/json","content-length":String(Buffer.byteLength(body))},body});
}
test("browser -> backend AUTH -> seller; never publish a caller's raw EVENT",async()=>{
  for (const mode of ["ok","denied","rejected","cancel","off","missing","forged"]) {
    const packet=sealInvite(seller,link);
    const frames:any[][]=[];
    const ws={onmessage:(_: {data:string})=>{}, close:()=>{},send:(s:string)=>frames.push(JSON.parse(s))};
    const controller=new AbortController();
    const post:typeof fetch=async(url,init)=>{
      assert.equal(url,"/api/buzz-invite");
      assert.equal(init?.credentials,"omit");
      assert.equal(init?.redirect,"error");
      assert.ok(!String(init?.body).includes("trial"));
      const req=new Request(request(JSON.parse(String(init?.body))),{signal:init?.signal});
      return forward(req,{secret,connect:()=>ws as unknown as WebSocket});
    };
    const result=publishInvite(packet,controller.signal,post);
    const done=mode==="ok"?result:assert.rejects(result);
    await new Promise(resolve=>setTimeout(resolve,0));
    const receive=(...args:unknown[])=>ws.onmessage({data:JSON.stringify(args)});
    receive("OK",packet.id,true);
    receive("AUTH","nonce");
    const auth=frames[0]?.[1];
    assert.equal(frames[0]?.[0],"AUTH");
    assert.equal(auth.pubkey,getPublicKey(service));
    assert.equal(verifyEvent(auth),true);
    assert.deepEqual(auth.tags,[["relay","wss://relay.maxplayer.ai"],["challenge","nonce"]]);
    assert.equal(auth.kind,22242);
    assert.equal(auth.content,"");
    receive("OK","unrelated",true);
    assert.equal(frames.length,1);
    if(mode==="cancel")controller.abort();
    receive("OK",auth.id,mode!=="denied");
    if(mode==="denied"||mode==="cancel"){await done;assert.equal(frames.length,1);continue;}
    assert.equal(frames[1]?.[0],"REQ");
    const sub=frames[1]?.[1];
    assert.deepEqual(frames[1]?.[2],{authors:[seller],kinds:[30340],"#d":["maxplayer-seller"],limit:1});
    const beat=heartbeat(Math.floor(Date.now()/1000),mode==="off"?[]:undefined);
    // An over-returning relay cannot revive a withdrawn listing or hide a newer opt-in.
    if(mode==="off" || mode==="ok")receive("EVENT",sub,heartbeat(beat.created_at-1,mode==="ok"?[]:undefined));
    if(mode!=="missing")receive("EVENT",sub,mode==="forged"?{...beat,sig:"0".repeat(128)}:beat);
    assert.equal(frames.length,2);
    receive("EOSE",sub);
    if(["off","missing","forged"].includes(mode)){await done;assert.equal(frames.length,2);continue;}
    assert.equal(frames[2]?.[0],"CLOSE");
    assert.equal(frames[3]?.[0],"EVENT");
    const event=frames[3]?.[1];
    assert.notEqual(event.id,packet.id);
    assert.ok(!JSON.stringify(frames).includes("trial"));
    assert.ok(!JSON.stringify(frames).includes(secret));
    assert.equal(verifyEvent(event),true);
    const rumor=unwrapEvent(event,sellerKey);
    assert.equal(rumor.kind,14);
    const body=JSON.parse(rumor.content);
    assert.equal(body.type,"maxplayer.buzz.forward.v1");
    assert.equal(body.packet.id,packet.id);
    assert.equal(receiveInvite(JSON.stringify(body.packet),sellerKey,new Set(),Math.floor(Date.now()/1000))?.link,link);
    receive("OK",packet.id,true);
    receive("OK",event.id,mode==="ok");
    await done;
  }
});
test("reject forged, stale and cross-origin requests before connecting",async()=>{
  const packet=sealInvite(seller,link);
  let connections=0;
  const opts={secret,connect:()=>{connections++;throw Error()}};
  assert.equal((await endpoint.fetch(request(packet))).status,503);
  assert.equal((await forward(request(packet),{...opts,secret:undefined})).status,503);
  assert.equal((await forward(request(packet,"https://not.example"),opts)).status,403);
  const unsized=(body:string)=>new Request(origin+"/api/buzz-invite",{method:"POST",headers:{origin,"content-type":"application/json"},body});
  assert.equal((await forward(unsized(" ".repeat(4097)),opts)).status,413);
  assert.equal((await forward(request(" ".repeat(4097)),opts)).status,413);
  assert.equal((await forward(unsized(""),opts)).status,400);
  for(const bad of [sealInvite(seller,link,now),{...packet,sig:"0".repeat(128)},
    {...packet,kind:3401},{...packet,link}, {link}])assert.equal((await forward(request(bad),opts)).status,400);
  assert.equal(connections,0);
  // A platform may leave out the length. The request is good, so it gets as far as the relay.
  assert.equal((await forward(unsized(JSON.stringify(packet)),opts)).status,503);
  assert.equal(connections,1);
  await assert.rejects(publishInvite(packet,new AbortController().signal,async()=>Response.json({id:"wrong"},{status:202})));
});
