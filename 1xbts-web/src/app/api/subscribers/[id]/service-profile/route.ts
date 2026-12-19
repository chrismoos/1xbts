// GET /api/subscribers/[id]/service-profile
// PUT /api/subscribers/[id]/service-profile
//
// Reads or updates the subscriber's supplementary service settings. The PUT
// body may hold any subset of the profile fields. Fields that are omitted keep
// their stored values.

import { getHlrClient, waitForHlrReady } from "@/lib/grpc/hlr-client";
import { apiError } from "@/lib/api-error";
import { ServiceProfile } from "@/lib/proto/hlr/v1/service";

export const dynamic = "force-dynamic";

type Ctx = { params: Promise<{ id: string }> };

export type ServiceProfileBody = ServiceProfile;

const BOOLEAN_FIELDS = [
  "callWaitingAuthorized",
  "callWaitingActive",
  "threeWayCallingAuthorized",
  "cnipAuthorized",
  "cnapAuthorized",
  "doNotDisturb",
  "terminationDenied",
  "voicemailEnabled",
] as const;

const NUMBER_FIELDS = ["cnirMode", "originationRestriction", "messageWaitingCount"] as const;

async function loadProfile(id: string, signal: AbortSignal): Promise<ServiceProfile> {
  const response = await getHlrClient().getServiceProfile({ subscriberId: id }, { signal });
  return ServiceProfile.fromPartial(response.profile ?? {});
}

export async function GET(_request: Request, ctx: Ctx) {
  const { id } = await ctx.params;
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), 5000);
  try {
    await waitForHlrReady();
    const body: ServiceProfileBody = await loadProfile(id, abort.signal);
    return Response.json(body);
  } catch (err) {
    return apiError(err, "load the calling features");
  } finally {
    clearTimeout(timeout);
  }
}

export async function PUT(request: Request, ctx: Ctx) {
  const { id } = await ctx.params;
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), 5000);
  try {
    const body = await request.json().catch(() => ({}));
    await waitForHlrReady();
    const profile = await loadProfile(id, abort.signal);
    for (const field of BOOLEAN_FIELDS) {
      if (typeof body[field] === "boolean") profile[field] = body[field];
    }
    for (const field of NUMBER_FIELDS) {
      if (Number.isInteger(body[field])) (profile as unknown as Record<string, unknown>)[field] = body[field];
    }
    if (typeof body.originationSingleNumber === "string") {
      profile.originationSingleNumber = body.originationSingleNumber;
    }
    if (typeof body.callerIdName === "string") {
      profile.callerIdName = body.callerIdName.trim();
    }
    if (Array.isArray(body.forwarding)) {
      profile.forwarding = ServiceProfile.fromPartial({ forwarding: body.forwarding }).forwarding;
    }
    await getHlrClient().setServiceProfile({ subscriberId: id, profile }, { signal: abort.signal });
    return Response.json(profile);
  } catch (err) {
    return apiError(err, "save the calling features");
  } finally {
    clearTimeout(timeout);
  }
}
