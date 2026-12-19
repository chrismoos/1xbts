import { getMscManagementClient, waitForManagementReady } from "@/lib/grpc/client";
import { apiError, badRequest } from "@/lib/api-error";

export const dynamic = "force-dynamic";

const MAX_COUNT = 255;

export async function PUT(
  request: Request,
  { params }: { params: Promise<{ id: string }> },
) {
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), 5000);

  try {
    const { id } = await params;
    const body = (await request.json().catch(() => null)) as { count?: unknown } | null;
    const count = Number(body?.count);
    if (!Number.isInteger(count) || count < 0 || count > MAX_COUNT) {
      return badRequest(`The message count must be a whole number from 0 to ${MAX_COUNT}`, "count");
    }
    await waitForManagementReady();
    const response = await getMscManagementClient().setMessageWaiting(
      { subscriberId: id, count },
      { signal: abort.signal },
    );
    return Response.json({ notified: response.notified });
  } catch (err) {
    return apiError(err, "set the voicemail count");
  } finally {
    clearTimeout(timeout);
  }
}
