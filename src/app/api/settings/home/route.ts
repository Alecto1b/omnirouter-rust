import { requireManagementAuth } from "@/lib/api/requireManagementAuth";
import { loadHomeSettings } from "./loadHomeSettings";
import { homeStatusResponse } from "./status";

export const dynamic = "force-dynamic";

export function GET(request: Request) {
  return homeStatusResponse(request, {
    authorize: requireManagementAuth,
    readSettings: loadHomeSettings,
    isBootstrapped: () => process.env.OMNIROUTE_BOOTSTRAPPED === "true",
  });
}
