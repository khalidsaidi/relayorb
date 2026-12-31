import { removeOld } from "../lib/uses.js";

// Runs once a day. It only removes records past their 90 days, so an extra call does nothing.
export async function GET(request) {
  if (request.headers.get("authorization") !== `Bearer ${process.env.CRON_SECRET}` || !process.env.CRON_SECRET) {
    return new Response("Not allowed", { status: 401 });
  }
  return Response.json({ removed: await removeOld() });
}
