import { useState, type ReactNode } from "react";
import { Dialog, DialogContent, DialogTitle } from "./ui/dialog";
import { cn } from "@/lib/utils";
export { DialogTitle };
export function ModalFrame({
  children,
  onClose,
  className,
  width,
  onEscapeKeyDown,
}: {
  children: ReactNode;
  onClose: () => void;
  className?: string;
  width?: number;
  onEscapeKeyDown?: (event: KeyboardEvent) => void;
}) {
  const [opener] = useState(() =>
    document.activeElement instanceof HTMLElement
      ? document.activeElement
      : null,
  );
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) onClose();
      }}
    >
      <DialogContent
        onEscapeKeyDown={onEscapeKeyDown}
        style={{
          position: "fixed",
          left: "50%",
          top: "50%",
          transform: "translate(-50%, -50%)",
          width: width ?? (className?.includes("compact-modal") ? 480 : 560),
          maxWidth: "calc(100vw - 48px)",
          maxHeight: "calc(100dvh - 48px)",
          translate: "none",
        }}
        onCloseAutoFocus={(event) => {
          event.preventDefault();
          if (opener?.isConnected) opener.focus();
        }}
        aria-describedby={undefined}
        showCloseButton={false}
        className={cn(
          "modal shadcn-dialog flex max-w-none translate-x-0 translate-y-0 flex-col gap-0 overflow-hidden",
          className,
        )}
      >
        {children}
      </DialogContent>
    </Dialog>
  );
}
export function ModalHeader({
  title,
  subtitle,
  icon,
  actions,
  className,
}: {
  title: ReactNode;
  subtitle?: ReactNode;
  icon?: ReactNode;
  actions?: ReactNode;
  className?: string;
}) {
  return (
    <div className={cn("modal-head", className)}>
      {icon && <div className="modal-head-icon">{icon}</div>}
      <div className="modal-head-copy">
        <DialogTitle asChild>
          <h2>{title}</h2>
        </DialogTitle>
        {subtitle && <p>{subtitle}</p>}
      </div>
      {actions && <div className="modal-head-actions">{actions}</div>}
    </div>
  );
}
export function ModalBody({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return <div className={cn("modal-body", className)}>{children}</div>;
}
export function ModalFooter({
  children,
  leading,
  className,
}: {
  children: ReactNode;
  leading?: ReactNode;
  className?: string;
}) {
  return (
    <div className={cn("modal-foot", className)}>
      {leading && <div className="modal-foot-leading">{leading}</div>}
      <div className="modal-foot-actions">{children}</div>
    </div>
  );
}
