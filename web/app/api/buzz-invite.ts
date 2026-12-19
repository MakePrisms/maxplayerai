import { checkRateLimit } from "@vercel/firewall";
import sellers from "../src/site/buzz-experts.json" with {type:"json"};
import { forward } from "../src/server/buzz-forward.js";

export default {
  async fetch(request:Request) {
    return forward(request,{
      sellers,
      secret:process.env.VERCEL_ENV==="production" && process.env.NODE_ENV==="production" ? process.env.BUZZ_RELAY_SECRET : undefined,
      async allow(seller){
        // Forward only the trusted platform IP and a validated production host.
        const headers=new Headers({host:new URL(request.url).host, "x-real-ip":request.headers.get("x-real-ip")??""});
        for(const [id,rateLimitKey] of [["buzz-invite-ip",undefined],["buzz-invite-seller",seller]] as const){
          const verdict=await checkRateLimit(id,{headers,rateLimitKey,timeout:1500});
          if(verdict.error || verdict.rateLimited!==false)return false;
        }
        return true;
      },
    });
  },
};
