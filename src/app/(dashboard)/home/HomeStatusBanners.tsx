"use client";

import { useEffect, useState } from "react";
import BootstrapBanner from "../dashboard/BootstrapBanner";
import FirstRunReadinessCard from "../dashboard/FirstRunReadinessCard";
import { fetchHomeStatus } from "./fetchHomeStatus";

export default function HomeStatusBanners() {
  const [status, setStatus] = useState<Awaited<ReturnType<typeof fetchHomeStatus>>>(null);
  useEffect(() => {
    const controller = new AbortController();
    void fetchHomeStatus(controller.signal).then((next) => {
      if (!controller.signal.aborted) setStatus(next);
    });
    return () => controller.abort();
  }, []);

  if (!status) return null;
  return (
    <>
      {status.bootstrapped && <BootstrapBanner />}
      <FirstRunReadinessCard setupComplete={status.setupComplete} />
    </>
  );
}
