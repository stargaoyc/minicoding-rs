import { create } from "zustand";

export type ToastVariant = "info" | "success" | "warning" | "error";

export interface ToastItem {
  id: string;
  message: string;
  variant: ToastVariant;
}

interface ToastState {
  toasts: ToastItem[];
  push: (message: string, variant?: ToastVariant, durationMs?: number) => void;
  dismiss: (id: string) => void;
}

let seq = 0;

export const useToastStore = create<ToastState>((set) => ({
  toasts: [],
  push: (message, variant = "info", durationMs = 3_500) => {
    const id = `toast-${Date.now()}-${++seq}`;
    set((s) => ({ toasts: [...s.toasts.slice(-4), { id, message, variant }] }));
    if (durationMs > 0) {
      window.setTimeout(() => {
        set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) }));
      }, durationMs);
    }
  },
  dismiss: (id) => set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })),
}));

export function notifyToast(
  message: string,
  variant: ToastVariant = "info",
  durationMs = 3_500,
): void {
  useToastStore.getState().push(message, variant, durationMs);
}
