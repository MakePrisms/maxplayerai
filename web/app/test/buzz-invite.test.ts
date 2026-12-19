import assert from "node:assert/strict";
import test from "node:test";
import { finalizeEvent, generateSecretKey, getPublicKey, verifyEvent } from "nostr-tools/pure";
import { unwrapEvent, createWrap, createSeal, createRumor } from "nostr-tools/nip59";
import { community, seatFor, sealInvite, publishInvite } from "../src/site/buzz-invite.js";
import { receiveInvite } from "../scripts/buzz-receive.js";

const sellerKey = generateSecretKey();
const seller = getPublicKey(sellerKey);
const otherKey = generateSecretKey();
const otherSeller = getPublicKey(otherKey);
const link = "https://trial.communities.buzz.xyz/invite/v2." + "A".repeat(43);
const now = 1750000000;
test("only an opted-in, unambiguous marketplace key can be selected", () => {
  assert.equal(seatFor([],seller),null);
  assert.equal(seatFor([seller],otherSeller),null);
  assert.equal(seatFor([seller,seller],seller),null);
  assert.equal(seatFor(["bad"],"bad"),null);
  assert.equal(seatFor([otherSeller,seller],seller),seller);
});
test("only canonical hosted Buzz v2 invites", () => {
  assert.equal(community(link),"trial");
  for (const bad of [link+"#x",link+"?k=v",link+"/",link.replace("https:","http:"),link.replace("trial","a@trial"),link.replace("trial","a.b"),link.replace("xyz","xyz.example"),link.slice(0,-1)]) {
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
  assert.deepEqual(open(now),{link,community:"trial",expires:now+900});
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
test("pre-cancelled sends never open a connection", async () => {
  const signal = AbortSignal.abort();
  await assert.rejects(publishInvite(sealInvite(seller,link,now),signal,()=>assert.fail()), /cancelled/);
});
test("only linked AUTH followed by the matching EVENT confirmation counts",async()=>{
  const wrapped=sealInvite(seller,link,now);
  for (const mode of ["ok","denied","rejected","cancel","changed"]) {
    const frames:unknown[][]=[];
    const ws={onmessage:(_: {data:string})=>{}, close:()=>{},send:(s:string)=>frames.push(JSON.parse(s))};
    const controller=new AbortController();
    const result=publishInvite(wrapped,controller.signal,()=>ws as unknown as WebSocket,()=>({
      async signEvent(template) {
        assert.deepEqual(template.tags,[["relay","wss://relay.maxplayer.ai"],["challenge","nonce"]]);
        assert.equal(template.kind,22242);
        assert.equal(template.content,"");
        if(mode==="changed") template.tags=[];
        return finalizeEvent(template,generateSecretKey());
      }
    }));
    const expectResult=mode==="ok"?result:assert.rejects(result);
    const receive=(...args:unknown[])=>ws.onmessage({data:JSON.stringify(args)});
    receive("OK",wrapped.id,true);
    receive("AUTH","nonce");
    if(mode==="cancel") controller.abort();
    await new Promise(resolve=>setTimeout(resolve,0));
    if(mode==="cancel"||mode==="changed"){
      await expectResult;assert.deepEqual(frames,[]);continue;
    }
    assert.equal(frames[0]?.[0],"AUTH");
    receive("OK","unrelated",true);
    assert.equal(frames.length,1);
    receive("OK",(frames[0]?.[1] as {id:string}).id,mode!=="denied");
    if(mode==="denied"){await expectResult;assert.equal(frames.length,1);continue;}
    assert.equal(JSON.stringify(frames[1]),JSON.stringify(["EVENT",wrapped]));
    receive("OK","unrelated",true);
    receive("OK",wrapped.id,mode==="ok");
    await expectResult;
  }
});
test("no linked signer means no publish attempt",async()=>{
  await assert.rejects(publishInvite(sealInvite(seller,link,now),new AbortController().signal,()=>assert.fail(),()=>undefined));
});
