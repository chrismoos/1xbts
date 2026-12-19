import { getSmscClient } from "@/lib/grpc/smsc-client";
import { apiError } from "@/lib/api-error";
import { PreviewMtEncodingRequest } from "@/lib/proto/smsc/v1/service";

export const dynamic = "force-dynamic";

export async function POST(request: Request) {
  try {
    const input = PreviewMtEncodingRequest.fromJSON(await request.json());
    return Response.json(await getSmscClient().previewMtEncoding(input, { signal: AbortSignal.timeout(5000) }));
  } catch (error) {
    return apiError(error, "preview the message encoding");
  }
}
