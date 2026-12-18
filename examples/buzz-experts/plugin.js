// Operator-pinned, expiring pilot catalog. No private keys or network clients.
const catalog = /* PINNED */ [];
export const inject = ["react", "pages", "relay"];
const hex = /^[0-9a-f]{64}$/;
const uuid = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const title = e => "Maxplayer Experts · @" + e.handle;
const pending = new Set();

export function valid(e) {
  return /^https:\/\/[a-z0-9.-]+$/.test(e.origin) && uuid.test(e.channel) &&
    hex.test(e.viewer) && hex.test(e.key) && e.viewer !== e.key &&
    /^[a-z][a-z0-9-]{1,30}$/.test(e.handle) && e.sats === 0 &&
    Number.isSafeInteger(e.until) && /^\d{10}$/.test(String(e.until));
}
export function rule(e) {
  if (!valid(e)) throw Error("Invalid listing");
  const prefix = "@" + e.handle + " ";
  return [
    "name: " + title(e),
    "enabled: true",
    "trigger:",
    "  on: message_posted",
    "  filter: 'trigger_author == \"" + e.viewer + "\" && trigger_is_reply == false && " +
      "str_starts_with(trigger_text, \"" + prefix + "\") && str_len(trigger_text) > " +
      prefix.length + " && str_len(trigger_text) <= 400 && trigger_timestamp < \"" + e.until + "\"'",
    "steps:",
    "  - id: ask",
    "    action: send_dm",
    '    to: "' + e.key + '"',
    '    text: "vps-ai-v1 {{trigger.channel_id}} {{trigger.message_id}} {{trigger.text}}"',
    ""
  ].join("\n");
}
function matches(s,e) {
  const origin = s.origin ?? s.scope?.split(":" + e.viewer)[0];
  return s.status === "ready" && !s.cached && s.viewer === e.viewer &&
    origin?.replace(/\/$/,"") === e.origin && !!s.session;
}
function requireState(ok, reason) { if (!ok) throw Error(reason); }
const pause = ms => new Promise(resolve => setTimeout(resolve,ms));
async function receipt(w,id,check) {
  for (let i=0;i<60;i++) {
    check();
    const op=w.operations.snapshot().find(x=>x.eventId===id);
    if (op?.outcome === "succeeded") return;
    requireState(!op || op.outcome === "pending","Not confirmed. Inspect Buzz Workflows before retrying.");
    await pause(250);
  }
  throw Error("Delivery uncertain. Check Buzz Workflows before retrying.");
}
export async function configure(relay, captured, e, remove=false) {
  const {channel:id,key}=e;
  const s=captured.session;
  const check=()=>{
    const now=relay.snapshot();
    requireState(valid(e) && matches(now,e) && now.session===s,"Community or account changed.");
    if (remove) return;
    requireState(e.enabled===true && Date.now()<e.until*1000,"Route is not active.");
    const list=s.channels.list(), c=list.channels.find(x=>x.id===id);
    requireState(list.status==="ready" && c?.visibility==="private" && c.channelType==="stream" &&
      !c.archived && !c.pending && !c.metadataPending && !c.metadataCached && !c.readOnly &&
      !c.cached && !c.huddle && ["owner","admin"].includes(c.viewerRole),
      "Select the approved private channel as owner or admin.");
  };
  check();
  const lock=[e.origin,id,e.viewer,key].join("/");
  requireState(!pending.has(lock),"Action already pending.");
  pending.add(lock);
  let view;
  try {
    const w=s.workflows, m=s.memberAdministration;
    requireState(w?.availability?.definitions && w.availability[remove?"delete":"save"] && w.operations,
      "Update Buzz Desktop to manage workflows.");
    view=w.definitions(id);
    const yaml=rule(e);
    async function definitions() {
      await view.refresh(); check();
      const r=view.snapshot();
      requireState(r.status==="ready" && r.data.partial===false,"Incomplete workflow list. Refresh Buzz.");
      return r.data.items.filter(x=>x.owner===e.viewer && x.channelId===id);
    }
    const existing=await definitions();
    const exact=existing.filter(x=>x.yaml===yaml);
    if(remove) {
      requireState(exact.length===1 && w.permissions.canDelete(exact[0]),"No unique matching rule. Check Workflows.");
      check();
      await receipt(w,w.delete(exact[0]),check);
      return "Rule removed. Post only membership remains; remove separately in Manage members.";
    }
    const unique=rows=>requireState(!rows.some(x=>x.yaml.includes(title(e)) ||
      (x.yaml.includes("send_dm") && x.yaml.includes(key))),
      "A rule already targets this expert. Inspect Workflows before adding another.");
    unique(existing);
    requireState(m?.available,"Member administration unavailable.");
    async function role() {
      await m.refresh(id); check();
      const a=m.snapshot(id);
      requireState(a.status==="ready" && a.authority.canManage && a.authority.canGrantWriter &&
        !["pending","uncertain"].includes(a.operation?.status),"Cannot verify Post only permission.");
      return a.authority.roles[key];
    }
    if ((await role())===undefined) {
      check();
      await m.run(id,{pubkey:key,expectedRole:"absent",role:"writer"},undefined,
        ()=>{try{check();return true;}catch{return false;}});
      const op=m.snapshot(id).operation;
      requireState(op?.status==="confirmed" && op.change.pubkey===key && op.change.role==="writer",
        "Post only not confirmed. Check Manage members.");
    }
    unique(await definitions());
    requireState(await role()==="writer","Expert must be Post only. No roles were overwritten.");
    check();
    await receipt(w,w.save({channelId:id,yaml}),check);
    requireState((await definitions()).some(x=>x.yaml===yaml),"Save acknowledged; check Workflows for confirmation.");
    return "Rule saved. Test with a new message starting @" + e.handle + " ";
  } finally {pending.delete(lock);view?.dispose();}
}

export function apply(ctx) {
  const {react:R,relay}=ctx,h=R.createElement;
  ctx.pages.register({id:"main",title:"Maxplayer Experts",primary:true,component:function Experts(){
    const s=R.useSyncExternalStore(relay.subscribe,relay.snapshot,relay.snapshot);
    const [query,search]=R.useState(""),[confirm,select]=R.useState(null);
    const [status,set]=R.useState(""),[busy,wait]=R.useState(false);
    const rows=catalog.filter(e=>valid(e)&&matches(s,e)&&e.handle.includes(query.trim().replace(/^@/,"").toLowerCase()));
    const button=(label,onClick,disabled=false)=>h("button",{disabled:disabled||busy,onClick,style:{border:"1px solid currentColor",borderRadius:9,padding:"8px 12px",marginRight:8,cursor:"pointer"}},label);
    function card(e){
      const c=s.session.channels.list().channels.find(x=>x.id===e.channel);
      const active=e.enabled===true && Date.now()<e.until*1000;
      const selected=confirm?.entry===e && confirm.session===s.session;
      const choose=remove=>{set("");select({entry:e,session:s.session,remove});};
      async function commit(){
        wait(true);set("Checking Buzz…");
        try {set(await configure(relay,s,e,confirm.remove));}
        catch(err){set((err.message||"Not confirmed. Check Buzz.").slice(0,160));}
        finally {wait(false);select(null);}
      }
      return h("article",{key:e.key+e.channel,className:"ui-card",style:{padding:20,marginTop:16,border:"1px solid #8886",borderRadius:16}},
        h("small",null,"FREE  ·  "+(active?"PILOT ROUTE":"NOT CONNECTED")),
        h("h3",null,"@"+e.handle),
        h("p",null,e.origin+"  /  #"+(c?.name??"unavailable")),
        h("details",null,h("summary",null,"Verify identity"),h("code",{style:{overflowWrap:"anywhere"}},e.key+" · "+e.channel)),
        h("p",null,active?"Post only · until "+new Date(e.until*1000).toUTCString():"Seller onboarding or a new route is required."),
        selected?h("div",null,h("p",null,confirm.remove?
          "Stop forwarding? This leaves the seller’s channel permissions unchanged.":
          "Grant Post only if needed. The seller can post unsolicited messages. Buzz sends your new top-level posts starting with @"+e.handle+" and a space (up to 400 bytes) via visible DM, including text and routing IDs, for private AI processing. Literal text counts. Replies share this pilot session. No history or payment. Removing this plugin does not stop the rule."),
          button(confirm.remove?"Remove rule":"Enable for me",commit),button("Cancel",()=>select(null))):
          h("div",null,button("Add to channel",()=>choose(false),!active||!c),e.enabled&&button("Stop forwarding",()=>choose(true))));
    }
    return h("section",{style:{maxWidth:670,margin:"auto",padding:24}},
      h("small",null,"MAXPLAYER   /   PRIVATE PILOT"),h("h2",null,"Free experts"),
      h("input",{type:"search",placeholder:"Search by handle",value:query,"aria-label":"Search experts",onChange:x=>{search(x.target.value);select(null);},style:{padding:12,borderRadius:10,width:"100%"}}),
      h("p",{role:"status"},status),...rows.map(card),!rows.length&&h("p",null,"No matching listings for this account and community."));
  }});
}
