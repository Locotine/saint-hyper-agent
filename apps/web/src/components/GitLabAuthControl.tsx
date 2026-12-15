// FILE: GitLabAuthControl.tsx
// Purpose: Remote-host GitLab ephemeral session (`gitlab-login`) status icon and device-flow dialog.

import type { GitLabAuthStatus } from "@saint/contracts";
import type { HostId } from "@saint/shared/hostId";
import { useCallback, useEffect, useRef, useState } from "react";

import { apiFor } from "~/hosts/hostApi";
import { readLocalNativeApi } from "~/nativeApi";
import { SidebarIconButton } from "./SidebarIconButton";
import { Button } from "./ui/button";
import {
  Dialog,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogPanel,
  DialogPopup,
  DialogTitle,
} from "./ui/dialog";
import { toastManager } from "./ui/toast";

function KeyGlyph(props: { readonly className?: string }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      className={props.className}
    >
      <circle cx="7.5" cy="15.5" r="4.5" />
      <path d="m21 2-9.6 9.6" />
      <path d="m15.5 7.5 3 3L22 7l-3-3" />
    </svg>
  );
}

function formatExpiryTime(expiresAt: string | null): string | null {
  if (!expiresAt) return null;
  const ms = Date.parse(expiresAt);
  if (!Number.isFinite(ms)) return null;
  return new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

export function GitLabAuthControl(props: {
  readonly hostId: HostId;
  readonly host: string;
  readonly offline: boolean;
}) {
  const { hostId, host, offline } = props;
  const [status, setStatus] = useState<GitLabAuthStatus | null>(null);
  const [dialogOpen, setDialogOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const notifiedExpiredRef = useRef(false);

  const resolveAuthApi = useCallback(() => {
    const api = apiFor(hostId);
    return api?.git?.gitLabAuth ?? null;
  }, [hostId]);

  const refreshStatus = useCallback(async () => {
    const authApi = resolveAuthApi();
    if (!authApi) return;
    try {
      const next = await authApi.status();
      setStatus(next);
    } catch {
      // Older remote servers may not implement gitLabAuth yet; stay hidden.
    }
  }, [resolveAuthApi]);

  useEffect(() => {
    if (offline) {
      setStatus(null);
      notifiedExpiredRef.current = false;
      return;
    }
    void refreshStatus();
  }, [offline, refreshStatus]);

  // Poll status while a device-authorization flow is waiting for browser approval.
  useEffect(() => {
    if (offline || !status?.pendingFlow) return;
    const timer = window.setInterval(() => {
      void refreshStatus();
    }, 1500);
    return () => window.clearInterval(timer);
  }, [offline, refreshStatus, status?.pendingFlow]);

  // Recheck right after the known expiry timestamp so the icon transitions cleanly to expired.
  useEffect(() => {
    if (offline || !status?.authenticated || !status.expiresAt) return;
    const expiresMs = Date.parse(status.expiresAt);
    if (!Number.isFinite(expiresMs)) return;
    const delayMs = Math.max(1_000, expiresMs - Date.now() + 1_500);
    const timer = window.setTimeout(() => {
      void refreshStatus();
    }, delayMs);
    return () => window.clearTimeout(timer);
  }, [offline, refreshStatus, status?.authenticated, status?.expiresAt]);

  // Notify once when a previously active session expires so the user can re-login seamlessly.
  useEffect(() => {
    if (!status?.expired) {
      notifiedExpiredRef.current = false;
      return;
    }
    if (notifiedExpiredRef.current) return;
    notifiedExpiredRef.current = true;
    toastManager.add({
      type: "warning",
      title: `Phiên GitLab trên ${host} đã hết hạn`,
      description:
        "Bấm biểu tượng khóa trên host để đăng nhập lại (không ảnh hưởng phiên đang chạy).",
    });
  }, [host, status?.expired]);

  const handleStartLogin = useCallback(async () => {
    const authApi = resolveAuthApi();
    if (!authApi) return;
    setBusy(true);
    try {
      const next = await authApi.startLogin();
      setStatus(next);
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Không thể bắt đầu đăng nhập GitLab",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  }, [resolveAuthApi]);

  const handleCancelLogin = useCallback(async () => {
    const authApi = resolveAuthApi();
    if (!authApi) return;
    setBusy(true);
    try {
      const next = await authApi.cancelLogin();
      setStatus(next);
    } finally {
      setBusy(false);
    }
  }, [resolveAuthApi]);

  const handleLogout = useCallback(async () => {
    const authApi = resolveAuthApi();
    if (!authApi) return;
    setBusy(true);
    try {
      const next = await authApi.logout();
      setStatus(next);
      toastManager.add({
        type: "success",
        title: `Đã đăng xuất GitLab trên ${host}`,
      });
    } catch (error) {
      toastManager.add({
        type: "error",
        title: "Không thể đăng xuất GitLab",
        description: error instanceof Error ? error.message : String(error),
      });
    } finally {
      setBusy(false);
    }
  }, [host, resolveAuthApi]);

  const handleOpenVerificationUrl = useCallback((url: string) => {
    const localApi = readLocalNativeApi();
    if (localApi?.shell?.openExternal) {
      void localApi.shell.openExternal(url);
      return;
    }
    window.open(url, "_blank", "noopener,noreferrer");
  }, []);

  if (offline || !status?.available) {
    return null;
  }

  const expiryLabel = formatExpiryTime(status.expiresAt);
  const tooltipText = status.authenticated
    ? expiryLabel
      ? `GitLab đã đăng nhập tới ${expiryLabel} (bấm để quản lý / đăng xuất)`
      : "GitLab đã đăng nhập (bấm để quản lý / đăng xuất)"
    : status.pendingFlow
      ? "Đang chờ xác thực GitLab…"
      : status.expired
        ? `Phiên GitLab trên ${host} đã hết hạn — bấm để đăng nhập lại`
        : `Đăng nhập GitLab trên ${host}`;

  return (
    <>
      <SidebarIconButton
        icon={KeyGlyph}
        label={tooltipText}
        tooltip={tooltipText}
        tooltipSide="top"
        iconClassName={
          status.authenticated
            ? "size-3.5 text-emerald-500"
            : status.pendingFlow
              ? "size-3.5 text-amber-500 animate-pulse"
              : status.expired
                ? "size-3.5 text-destructive"
                : "size-3.5"
        }
        className="mr-0.5 opacity-100"
        onClick={() => {
          setDialogOpen(true);
          void refreshStatus();
        }}
      />

      <Dialog open={dialogOpen} onOpenChange={setDialogOpen}>
        <DialogPopup className="max-w-md">
          <DialogHeader>
            <DialogTitle>GitLab trên {host}</DialogTitle>
            <DialogDescription>
              Phiên tạm thời trong bộ nhớ (tối đa 2 giờ). Đăng nhập lại sẽ cập nhật token ngay cho
              Git UI, Claude/Codex và Terminal đang mở mà không làm gián đoạn phiên remote.
            </DialogDescription>
          </DialogHeader>

          <DialogPanel className="space-y-3 text-ui">
            {status.authenticated ? (
              <div className="space-y-1 rounded-md border border-emerald-500/30 bg-emerald-500/10 p-3">
                <div className="font-medium text-emerald-600 dark:text-emerald-400">
                  Đã đăng nhập GitLab{expiryLabel ? ` tới ${expiryLabel}` : ""}
                </div>
                {status.statusText ? (
                  <p className="break-words text-ui-xs text-muted-foreground">
                    {status.statusText}
                  </p>
                ) : null}
              </div>
            ) : status.expired && !status.pendingFlow ? (
              <div className="space-y-1 rounded-md border border-amber-500/40 bg-amber-500/10 p-3">
                <div className="font-medium text-amber-700 dark:text-amber-300">
                  Phiên GitLab đã hết hạn
                </div>
                <p className="text-ui-xs text-muted-foreground">
                  Bấm Đăng nhập lại để cấp token mới. Các phiên chat và terminal đang chạy trên{" "}
                  {host} vẫn tiếp tục bình thường.
                </p>
              </div>
            ) : null}

            {status.pendingFlow ? (
              <div className="space-y-3 rounded-md border border-border bg-muted/40 p-3">
                <div className="font-medium text-ui-sm">Đang chờ bạn bấm Authorize trên GitLab</div>

                {status.pendingFlow.userCode ? (
                  <div className="select-all rounded-md border border-border bg-background px-3 py-2 text-center font-mono font-semibold text-ui-lg tracking-widest">
                    {status.pendingFlow.userCode}
                  </div>
                ) : null}

                {status.pendingFlow.verificationUrl ? (
                  <Button
                    type="button"
                    variant="default"
                    size="sm"
                    className="w-full"
                    onClick={() => handleOpenVerificationUrl(status.pendingFlow!.verificationUrl!)}
                  >
                    Mở trang xác thực GitLab
                  </Button>
                ) : null}

                {!status.pendingFlow.verificationUrl && !status.pendingFlow.userCode ? (
                  <pre className="max-h-36 overflow-auto whitespace-pre-wrap rounded bg-background p-2 font-mono text-ui-xs text-muted-foreground">
                    {status.pendingFlow.rawOutput || "Đang khởi tạo phiên đăng nhập…"}
                  </pre>
                ) : null}

                <div className="rounded-md border border-amber-500/30 bg-amber-500/10 p-2 text-ui-xs text-amber-700 dark:text-amber-300">
                  Chỉ bấm Authorize khi mã trên trình duyệt khớp đúng mã vừa hiển thị ở đây.
                </div>
              </div>
            ) : null}

            {status.lastError ? (
              <div className="break-words rounded-md border border-destructive/30 bg-destructive/10 p-2.5 text-ui-xs text-destructive">
                {status.lastError}
              </div>
            ) : null}
          </DialogPanel>

          <DialogFooter>
            {status.pendingFlow ? (
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={busy}
                onClick={() => void handleCancelLogin()}
              >
                Hủy chờ
              </Button>
            ) : status.authenticated ? (
              <>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={busy}
                  onClick={() => void handleStartLogin()}
                >
                  Đăng nhập lại
                </Button>
                <Button
                  type="button"
                  variant="destructive"
                  size="sm"
                  disabled={busy}
                  onClick={() => void handleLogout()}
                >
                  Đăng xuất ngay
                </Button>
              </>
            ) : (
              <Button
                type="button"
                variant="default"
                size="sm"
                disabled={busy}
                onClick={() => void handleStartLogin()}
              >
                {status.expired ? "Đăng nhập lại GitLab" : "Đăng nhập GitLab"}
              </Button>
            )}
          </DialogFooter>
        </DialogPopup>
      </Dialog>
    </>
  );
}
