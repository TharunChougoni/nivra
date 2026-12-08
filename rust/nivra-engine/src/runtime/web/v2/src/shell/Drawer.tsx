import * as Dialog from "@radix-ui/react-dialog";
import { AnimatePresence, m } from "motion/react";
import { X } from "lucide-react";
import type { ReactNode } from "react";
import { cn } from "../ui/cn";
import { IconButton } from "../ui/primitives";
import { DURATION, EASE_OUT } from "../ui/motion";

/** A side sheet over a blurred scrim, sliding in from `side`. */
export function Drawer({
  open,
  onOpenChange,
  side = "right",
  title,
  description,
  closeLabel,
  children,
  className,
  hideHeader,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  side?: "left" | "right";
  title: string;
  description?: string;
  closeLabel: string;
  children: ReactNode;
  className?: string;
  hideHeader?: boolean;
}) {
  const offset = side === "right" ? 24 : -24;
  return (
    <Dialog.Root open={open} onOpenChange={onOpenChange}>
      <AnimatePresence>
        {open && (
          <Dialog.Portal forceMount>
            <Dialog.Overlay asChild forceMount>
              <m.div
                className="fixed inset-0 z-40 bg-scrim backdrop-blur-[3px]"
                initial={{ opacity: 0 }}
                animate={{ opacity: 1 }}
                exit={{ opacity: 0, transition: { duration: DURATION.fast } }}
                transition={{ duration: DURATION.base }}
              />
            </Dialog.Overlay>
            <Dialog.Content
              asChild
              forceMount
              aria-describedby={undefined}
              onOpenAutoFocus={(e) => {
                e.preventDefault();
                (e.currentTarget as HTMLElement | null)?.focus();
              }}
            >
              <m.aside
                tabIndex={-1}
                initial={{ opacity: 0, x: offset }}
                animate={{ opacity: 1, x: 0 }}
                exit={{
                  opacity: 0,
                  x: offset,
                  transition: { duration: DURATION.fast, ease: "easeIn" },
                }}
                transition={{ duration: DURATION.slow, ease: EASE_OUT }}
                className={cn(
                  "fixed inset-y-0 z-50 flex w-[min(420px,calc(100vw-48px))] flex-col border-line bg-overlay shadow-dialog",
                  side === "right" ? "right-0 border-l" : "left-0 border-r",
                  className,
                )}
              >
                {hideHeader ? (
                  <Dialog.Title className="sr-only">{title}</Dialog.Title>
                ) : (
                  <header className="flex items-start gap-3 border-b border-line-subtle px-5 py-4">
                    <div className="min-w-0 flex-1">
                      <Dialog.Title className="text-title font-medium text-text">
                        {title}
                      </Dialog.Title>
                      {description && (
                        <Dialog.Description className="mt-0.5 text-dense text-text-3">
                          {description}
                        </Dialog.Description>
                      )}
                    </div>
                    <Dialog.Close asChild>
                      <IconButton
                        icon={X}
                        label={closeLabel}
                        className="-mr-2"
                      />
                    </Dialog.Close>
                  </header>
                )}
                <div className="min-h-0 flex-1 overflow-y-auto">{children}</div>
              </m.aside>
            </Dialog.Content>
          </Dialog.Portal>
        )}
      </AnimatePresence>
    </Dialog.Root>
  );
}
