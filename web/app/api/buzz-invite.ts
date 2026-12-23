import { forward } from "../src/server/buzz-forward.js";

export default {
  async fetch(request:Request) {
    return forward(request,{
      secret:process.env.BUZZ_ENABLED==="1" && process.env.VERCEL_ENV==="production" && process.env.NODE_ENV==="production" ? process.env.BUZZ_RELAY_SECRET : undefined,
    });
  },
};
