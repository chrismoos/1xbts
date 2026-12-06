import { getHlrClient, waitForHlrReady } from "@/lib/grpc/hlr-client";
import { apiError, badRequest } from "@/lib/api-error";
import { mobileLookup } from "@/lib/mobile-identity";

export const dynamic = "force-dynamic";

export async function GET(request: Request) {
  const params = new URL(request.url).searchParams;
  const lookup = mobileLookup(params.get("kind") ?? "", params.get("value") ?? "");
  if (!lookup) return badRequest("Choose a valid MEID, ESN, IMSI, or subscriber ID.");
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), 5000);
  try {
    await waitForHlrReady();
    const hlr = getHlrClient();
    const options = { signal: abort.signal };
    if (lookup.kind === "imsi") {
      const result = await hlr.resolveSubscriberByImsi({ imsi: lookup.value }, options);
      if (!result.subscriber) return Response.json({});
      const detail = await hlr.getSubscriber({ subscriberId: result.subscriber.subscriberId }, options);
      return Response.json({ subscriber: detail.subscriber });
    }
    const result = lookup.kind === "subscriber"
      ? await hlr.getSubscriber({ subscriberId: lookup.value }, options)
      : await hlr.resolveSubscriberByHardwareIdentity({
          identity: lookup.kind === "meid" ? { meid: lookup.value } : { esn: parseInt(lookup.value, 16) },
          matchImei: true,
        }, options);
    return Response.json({ subscriber: result.subscriber });
  } catch (err) {
    return apiError(err, "look up the handset");
  } finally {
    clearTimeout(timeout);
  }
}
