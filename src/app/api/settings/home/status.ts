type HomeStatusDependencies = {
  authorize: (request: Request) => Promise<Response | null>;
  readSettings: () => Promise<{ setupComplete?: unknown }>;
  isBootstrapped: () => boolean;
};

/** Display-only projection. Authentication errors must not turn into defaults. */
export async function homeStatusResponse(request: Request, deps: HomeStatusDependencies) {
  const denied = await deps.authorize(request);
  if (denied) return denied;

  const settings = await deps.readSettings();
  return Response.json(
    { setupComplete: Boolean(settings.setupComplete), bootstrapped: deps.isBootstrapped() },
    { headers: { "Cache-Control": "private, no-store" } }
  );
}
