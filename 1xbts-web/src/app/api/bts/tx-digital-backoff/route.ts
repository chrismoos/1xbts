import { cellRequestFromUrl, selectorFromUrl } from "@/lib/cell";
import { getNetworkManagementClient, waitForManagementReady } from "@/lib/grpc/client";
import { apiError } from "@/lib/api-error";

export const dynamic = "force-dynamic";

const REQUEST_TIMEOUT_MS = 5000;

export async function POST(request: Request) {
  const abort = new AbortController();
  const timeout = setTimeout(() => abort.abort(), REQUEST_TIMEOUT_MS);

  try {
    const selector = selectorFromUrl(request.url);
    const { cell } = cellRequestFromUrl(request.url);
    const body = (await request.json()) as { txDigitalBackoff?: number };
    const txDigitalBackoff = Number(body.txDigitalBackoff);
    if (!(txDigitalBackoff > 0 && txDigitalBackoff <= 1)) {
      return Response.json(
        { message: "The backoff must be greater than 0 and at most 1." },
        { status: 400 },
      );
    }

    await waitForManagementReady();
    const client = getNetworkManagementClient();
    const result = await client.setTxDigitalBackoff(
      { selector, request: { cell, txDigitalBackoff } },
      { signal: abort.signal },
    );
    return Response.json(result);
  } catch (err) {
    return apiError(err, "change the TX digital backoff");
  } finally {
    clearTimeout(timeout);
  }
}
