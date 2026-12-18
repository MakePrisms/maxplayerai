import test from 'node:test';
import assert from 'node:assert/strict';
import {bindRoute,choices,configure,rule,valid} from './plugin.js';
const first={origin:"https://example.org",channel:"00000000-0000-4000-8000-000000000001",viewer:"a".repeat(64),handle:"math-lab",key:"b".repeat(64),sats:0,enabled:true,until:Math.floor(Date.now()/1000)+1200};
const second={...first,handle:"field-notes",key:"c".repeat(64)};
function mock(){
 const writes=[],items=[],ops=[],roles={},channel={id:first.channel,name:"sandbox",channelType:"stream",visibility:"private",viewerRole:"admin"};
 const authority={roles,canGrantWriter:true,canManage:true};
 const admin={available:true,snapshot:()=>({status:"ready",authority,operation:admin.op}),
   refresh:async()=>{},run:async(id,change)=>{
    assert.equal(id,first.channel); assert.equal(change.expectedRole,"absent");assert.equal(change.role,"writer");
    writes.push("grant"); roles[change.pubkey]=change.role;admin.op={status:"confirmed",change};
   }};
 const session={relayAuthor:"d".repeat(64),read:async()=>[{kind:13534,pubkey:"d".repeat(64),tags:[["member",first.viewer,"admin"],["member",first.key,"member"]]}],channels:{list:()=>({status:"ready",channels:[channel]})},memberAdministration:admin,
 workflows:{availability:{definitions:true,save:true,delete:true},permissions:{canDelete:()=>true},
 definitions:()=>({snapshot:()=>({status:"ready",data:{items,partial:false}}),refresh:async()=>{},dispose(){}}),
 operations:{snapshot:()=>ops},save:input=>{
 writes.push("save");items.push({...input,owner:first.viewer});ops.push({eventId:ops.length,outcome:"succeeded"});return ops.length-1},
 delete:x=>{writes.push("delete");items.splice(items.indexOf(x),1);ops.push({eventId:ops.length,outcome:"succeeded"});return ops.length-1}}};
 const now={status:"ready",viewer:first.viewer,session,origin:first.origin};
 return {admin,channel,writes,items,ops,now,roles,authority,go:(e=first,remove=false)=>configure({snapshot:()=>now},{...now},e,remove)};
}
test("two distinct free destinations, stop only the selected rule",async()=>{
 const m=mock();await m.go();await m.go(second);
 assert.deepEqual(m.writes,["grant","save","grant","save"]);
 assert.ok(m.items[0].yaml.includes(first.key));assert.ok(!m.items[0].yaml.includes(second.key));
 await m.go(first,true);assert.equal(m.items[0].yaml,rule(second));assert.equal(m.roles[first.key],"writer");
});
test("existing writer, concurrent clicks and later duplicate",async()=>{
 const m=mock();m.roles[first.key]="writer";
 const a=m.go();await assert.rejects(m.go());await a;await assert.rejects(m.go());assert.deepEqual(m.writes,["save"]);
});
for(const [label,change] of Object.entries({
 guest:m=>m.roles[first.key]="guest",participant:m=>m.roles[first.key]="member",
 old:m=>m.authority.canGrantWriter=undefined,public:m=>m.channel.visibility="public",
 cached:m=>m.now.cached=true,foreign:m=>m.now.origin="https://example.org.evil.test",
 account:m=>m.now.viewer=second.key, pending:m=>m.admin.op={status:"uncertain"},
 switch:m=>m.admin.refresh=async()=>{m.now.session={}},
 partial:m=>m.now.session.workflows.definitions=()=>({refresh:async()=>{},snapshot:()=>({status:"ready",data:{items:[],partial:true}}),dispose(){}}),
})){
 test("no grant or workflow: "+label,async()=>{const m=mock();change(m);await assert.rejects(m.go());assert.deepEqual(m.writes,[])})
}
test("fail closed on altered or disabled listings",async()=>{
 for(const d of [{sats:1},{enabled:false},{until:1000000000},{handle:"bad'\nsteps:"},{key:"bad"}]){
 const m=mock();await assert.rejects(m.go({...first,...d}));assert.deepEqual(m.writes,[])}
 assert.equal(valid(first),true)
});
test("unconfirmed role cannot authorize a save",async()=>{
 const m=mock();m.admin.run=async()=>{};await assert.rejects(m.go());assert.deepEqual(m.items,[])
});
test("readback missing is not success",async()=>{
 const m=mock();m.now.session.workflows.save=()=>{m.ops.push({eventId:"x",outcome:"succeeded"});return "x"};
 await assert.rejects(m.go(),/acknowledged/)
});
test("a longer handle does not shadow its prefix",async()=>{
 const m=mock();await m.go();await m.go({...second,handle:"math"});
 assert.equal(m.items.length,2);
});
test("scope guard refuses a mid-grant account change",async()=>{
 const m=mock();m.admin.run=async(id,change,unused,guard)=>{
   assert.equal(guard(),true);m.now.viewer=second.key;assert.equal(guard(),false);
 };
 await assert.rejects(m.go(),/not confirmed/);assert.deepEqual(m.writes,[]);
});
test("a failed workflow receipt is not a confirmation",async()=>{
 const m=mock();m.now.session.workflows.save=()=>{m.ops.push({eventId:"x",outcome:"failed"});return "x"};
 await assert.rejects(m.go(),/Not confirmed/);
});
test("only locally eligible streams, live targets require explicit approval",()=>{
 const m=mock(),a=m.channel,b={...a,id:a.id.slice(0,-1)+"2",name:"team-b",visibility:"public"};
 const list={status:"ready",channels:[a,b,...[{channelType:"dm"},{channelType:"solo"},{visibility:undefined},{viewerRole:"member"},{cached:true},{metadataPending:true},{archived:true},{readOnly:true},{huddle:true}].map(d=>({...a,...d}))]};
 assert.deepEqual(choices(list,{...first,enabled:false}),[a,b]);
 assert.deepEqual(choices(list,first),[a]);
 assert.deepEqual(choices(list,{...first,additionalChannels:[b.id]}),[a,b]);
 assert.deepEqual(choices({...list,status:"loading"},first),[]);
 assert.equal(valid({...first,additionalChannels:["*"]}),false);
 assert.equal(valid({...first,additionalChannels:[b.id,b.id]}),false);
});
test("two selected channels get separate rules; stopping one leaves its sibling",async()=>{
 const m=mock(),a=m.channel,b={...a,id:a.id.slice(0,-1)+"2",name:"team-b"},c={...a,id:a.id.slice(0,-1)+"3",name:"untouched"};
 m.now.session.channels.list=()=>({status:"ready",channels:[a,b,c]});
 m.roles[first.key]="writer";
 await m.go();await m.go({...first,channel:b.id});
 assert.deepEqual(m.items.map(x=>x.channelId),[a.id,b.id]);
 await m.go(first,true);assert.deepEqual(m.items.map(x=>x.channelId),[b.id]);
});
test("portable seller binds to current community and account only when a channel is chosen",async()=>{
 const {viewer,origin,channel,...seller}=first;
 const portable={...seller,scope:"active"};
 const m=mock();
 const other={...m.now,origin:"https://other.example.org",viewer:"d".repeat(64)};
 const b="00000000-0000-4000-8000-000000000099";
 assert.deepEqual(choices({status:"ready",channels:[m.channel]},portable),[m.channel]);
 const route=bindRoute(m.now,portable,channel);
 assert.equal(route.origin,origin);assert.equal(route.viewer,viewer);
 const next=bindRoute(other,portable,b);
 assert.equal(next.origin,other.origin);assert.equal(next.channel,b);
 assert.ok(rule(next).includes(other.viewer));assert.ok(!rule(next).includes(viewer));
 assert.equal(bindRoute(other,first,b),undefined);
 for(const d of [{cached:true},{denied:true},{status:"connecting"},{scope:origin+":"+other.viewer},{viewer:portable.key}])
   assert.equal(bindRoute({...m.now,...d},portable,b),undefined);
 m.admin.refresh=async()=>{m.now.origin=other.origin};
 await assert.rejects(m.go(route),/changed/);assert.deepEqual(m.writes,[]);
});
test("public Participate requires explicit opt-in and fresh authority, never changes existing roles",async()=>{
 const m=mock(); m.channel.visibility="public"; m.authority.canGrantWriter=false;
 const participate=()=>configure({snapshot:()=>m.now},{...m.now},first,false,"public");
 await assert.rejects(m.go());assert.deepEqual(m.writes,[]);
 m.roles[first.key]="guest";await assert.rejects(participate());assert.deepEqual(m.writes,[]);
 delete m.roles[first.key];
 m.admin.run=async(id,change,unused,guard)=>{
  assert.equal(guard(),true); assert.equal(change.expectedRole,"absent");assert.equal(change.role,"member");
  m.writes.push("member");m.roles[first.key]=change.role;m.admin.op={status:"confirmed",change};
 };
 await participate();assert.deepEqual(m.writes,["member","save"]);
});
test("changed public channel fails closed at grant and before save",async()=>{
 const m=mock();m.channel.visibility="public";m.authority.canGrantWriter=false;
 m.admin.run=async(id,change,unused,guard)=>{
  m.channel.visibility="private";assert.equal(guard(),false);
 };
 await assert.rejects(configure({snapshot:()=>m.now},{...m.now},first,false,"public"));
 assert.deepEqual(m.writes,[]);
});

import {pairing} from './plugin.js';
test("paired activation verifies admission before grant and seller receipt before save",async()=>{
 const m=mock(),route={...first,scope:"active"},url="https://service.example.org";
 const pair=pairing({request:async req=>{
   assert.equal(req.url,url+"/pair");
   assert.deepEqual(req.headers,{"Content-Type":"application/json"});
   assert.deepEqual(Object.keys(JSON.parse(req.body)),["phase","origin","viewer","channel","key","handle","until"]);
   m.writes.push(JSON.parse(req.body).phase);
   return {status:200,body:req.body};
 }},url);
 await configure({snapshot:()=>m.now},{...m.now},route,false,"private",pair);
 assert.deepEqual(m.writes,["check","grant","listen","save"]);
});
for(const mode of ["missing","stale","unconfirmed","switch","removed"]){
 test("pairing blocks forwarding: "+mode,async()=>{
  const m=mock(),pair=pairing({request:async({body})=>{
    if(mode==="missing")return {status:409};
    if(mode==="stale")return {status:200,body:"stale"};
    if(JSON.parse(body).phase==="listen"){
      if(mode==="switch")m.now.session={};
      if(mode==="removed")delete m.roles[first.key];
      if(mode==="unconfirmed")return {status:503};
    }
    return {status:200,body};
  }},"https://service.example.org");
  await assert.rejects(configure({snapshot:()=>m.now},{...m.now},{...first,scope:"active"},false,"private",pair));
  assert.deepEqual(m.writes,["missing","stale"].includes(mode)?[]:["grant"]);
 });
}

import {membershipTarget} from "./plugin.js";
test("missing expert stays local until admission; retry rechecks roster", async()=>{
 const m=mock(),s=m.now.session,read=s.read,route={...first,scope:"active"};
 const go=()=>configure({snapshot:()=>m.now},{...m.now},route,false,"private",async phase=>m.writes.push(phase));
 s.read=async (filter,opts)=>{
   assert.deepEqual(filter,[{kinds:[13534],authors:[s.relayAuthor],limit:1}]);
   assert.equal(opts.fresh,true);
   return [{kind:13534,pubkey:s.relayAuthor,tags:[["member",first.viewer,"admin"]]}];
 };
 await assert.rejects(go(),/Community approval required/);
 assert.deepEqual(m.writes,[]);
 assert.deepEqual(membershipTarget(first.origin,first.viewer),{version:1,kind:"settings",section:"buzz.moderation/membership",scope:{communityOrigin:first.origin,viewer:first.viewer},route:{version:1,params:"direct"}});
 s.read=read;
 await go();
 assert.deepEqual(m.writes,["check","grant","listen","save"]);
});

test("only paired public streams opt into tagged thread routing",async()=>{
 const m=mock(), e={...first,scope:"active"}, phases=[];
 m.channel.visibility="public";m.authority.canGrantWriter=false;
 m.roles[e.key]="member";
 await configure({snapshot:()=>m.now},{...m.now},e,false,"public",async(phase,r)=>phases.push([phase,r.threaded]));
 assert.deepEqual(phases,[["check",true],["listen",true]]);
 const yaml=m.items[0].yaml;
 assert.match(yaml,/vps-thread-v1/);
 assert.match(yaml,/str_starts_with\(trigger_text, "@math-lab "/);
 assert.doesNotMatch(yaml,/trigger_is_reply == false/);
 assert.match(rule(e),/trigger_is_reply == false/);
});

test("paired private rule separates tagged roots and replies, retaining writer",async()=>{
 const m=mock(), e={...first,scope:"active"};
 await configure({snapshot:()=>m.now},{...m.now},e,false,"private",async()=>{});
 assert.equal(m.roles[e.key],"writer");
 const yaml=m.items[0].yaml;
 assert.match(yaml,/if: "trigger_is_reply == false"[^]*vps-ai-v1/);
 assert.match(yaml,/if: "trigger_is_reply == true"[^]*vps-channel-v2/);
 assert.match(yaml,/str_starts_with\(trigger_text, "@math-lab "/);
 assert.doesNotMatch(yaml,/vps-thread-v1/);
});

import { fetchDirectory } from "./plugin.js";

test("directory discards all remote route fields and rejects stale or ambiguous data", async () => {
  const asOf = Math.floor(Date.now() / 1000);
  const seller = {
    key: first.key, at: asOf, name: "Math", about: "Algebra", skills: "node",
    availability: "Available", rate: 0, free: true,
  };
  const read = (sellers, time = asOf) => fetchDirectory({
    request: async () => ({ status: 200, body: JSON.stringify({ asOf: time, sellers }) }),
  }, first.origin);
  const data = await read([{ ...first, ...seller, scope: "active" }]);
  assert.deepEqual(data.byKey.get(first.key), seller);
  assert.equal(valid(data.byKey.get(first.key)), false);
  await assert.rejects(read([seller, seller]));
  await assert.rejects(read([seller], asOf - 70));
  for (const patch of [{ name: "fake\u202e" }, { key: "bad" }, { rate: 1 },
    { free: 1 }, { at: asOf + 61 }, { availability: "Guaranteed" }]) {
    await assert.rejects(read([{ ...seller, ...patch }]));
  }
});

test("lost availability prevents channel writes but never blocks removal", async () => {
  const m = mock();
  let available = true;
  m.admin.refresh = async () => { available = false; };
  const run = (remove) => configure({ snapshot: () => m.now }, m.now, first,
    remove, "private", undefined, () => available);
  await assert.rejects(run(false), /availability/);
  assert.deepEqual(m.writes, []);
  await m.go();
  await run(true);
  assert.deepEqual(m.writes, ["grant", "save", "delete"]);
});
