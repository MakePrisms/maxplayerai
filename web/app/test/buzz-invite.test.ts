import assert from "node:assert/strict";
import test from "node:test";
import { generateSecretKey, getPublicKey, verifyEvent } from "nostr-tools/pure";
import { unwrapEvent, createWrap, createSeal, createRumor } from "nostr-tools/nip59";
import { community, seatFor, sealInvite, publishInvite } from "../src/site/buzz-invite.js";
import { receiveInvite } from "../scripts/buzz-inbox.js";

const inbox = generateSecretKey();
const seat = { seller: getPublicKey(generateSecretKey()), inbox: getPublicKey(inbox) };
const link = "https://trial.communities.buzz.xyz/invite/v2." + "A".repeat(43);
const now = 1750000000;
test("only an opted-in unambiguous expert with a separate inbox", () => {
  assert.equal(seatFor([],seat.seller),null);
  assert.equal(seatFor([seat],seat.inbox),null);
  assert.equal(seatFor([seat,seat],seat.seller),null);
  assert.equal(seatFor([{...seat,inbox:seat.seller}],seat.seller),null);
  assert.deepEqual(seatFor([seat],seat.seller),seat);
});
test("only canonical hosted Buzz v2 invites", () => {
  assert.equal(community(link),"trial");
  for (const bad of [link+"#x",link+"?k=v",link+"/",link.replace("https:","http:"),link.replace("trial","a@trial"),link.replace("trial","a.b"),link.replace("xyz","xyz.example"),link.slice(0,-1)]) {
    assert.equal(community(bad),null);
    assert.throws(()=>sealInvite(seat,bad));
  }
});
test("round trip without relay plaintext; wrong keys, expired and replayed requests fail closed",()=>{
  const wrapped=sealInvite(seat,link,now);
  assert.equal(wrapped.kind,1059);
  assert.deepEqual(wrapped.tags,[["p",seat.inbox]]);
  assert.equal(verifyEvent(wrapped),true);
  assert.ok(!JSON.stringify(wrapped).includes("trial"));
  assert.throws(()=>unwrapEvent(wrapped,generateSecretKey()));
  const seen=new Set<string>();
  const open=(t:number)=>receiveInvite(JSON.stringify(wrapped),inbox,seat.seller,seen,t);
  assert.equal(open(now+900),null);
  assert.equal(open(now-120),null);
  assert.equal(receiveInvite(JSON.stringify(wrapped),inbox,seat.inbox,seen,now),null);
  assert.equal(receiveInvite(JSON.stringify({...wrapped,sig:"0".repeat(128)}),inbox,seat.seller,seen,now),null);
  assert.deepEqual(open(now),{link,community:"trial",expires:now+900});
  assert.equal(open(now),null);
  const sk=generateSecretKey();
  const other=createRumor({kind:14,created_at:now,content:link,tags:[["p",seat.inbox]]},sk);
  assert.equal(receiveInvite(JSON.stringify(createWrap(createSeal(other,sk,seat.inbox),seat.inbox)),inbox,seat.seller,seen,now),null);
});
test("only matching positive relay acknowledgement counts",async()=>{
  const wrapped=sealInvite(seat,link,now);
  for (const ok of [true,false]) {
    const ws={onopen:()=>{}, onmessage:(_: {data:string})=>{}, close:()=>{},send:(s:string)=>assert.equal(s,JSON.stringify(["EVENT",wrapped]))};
    const result=publishInvite(wrapped,new AbortController().signal,()=>ws as unknown as WebSocket);
    ws.onopen();
    ws.onmessage({data:JSON.stringify(["OK","unrelated",!ok])});
    ws.onmessage({data:JSON.stringify(["OK",wrapped.id,ok])});
    if (ok) await result; else await assert.rejects(result);
  }
});
