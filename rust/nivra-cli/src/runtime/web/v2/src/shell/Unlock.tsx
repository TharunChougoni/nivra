import {
  ArrowRight,
  Eye,
  EyeOff,
  KeyRound,
  Loader2,
  ShieldCheck,
} from "lucide-react";
import { m } from "motion/react";
import { useState } from "react";
import { useWorkspace } from "../app/workspace";
import { ApiError } from "../api";
import { SHELL, UNLOCK, failureText } from "../labels";
import { cn } from "../ui/cn";
import { DURATION, EASE_OUT } from "../ui/motion";
import { Wordmark } from "./Sidebar";

/** Token entry. The token is checked against `/api/v1/meta` and kept for this tab. */
export function Unlock() {
  const [state, app] = useWorkspace();
  const [token, setToken] = useState("");
  const [shown, setShown] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  // A token saved in this tab is being checked without the form.
  const checking = busy || !!state.token;

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    if (!token.trim()) {
      setError(UNLOCK.errors.empty);
      return;
    }
    setBusy(true);
    setError("");
    try {
      await app.authenticate(token);
    } catch (failure) {
      const code =
        failure instanceof ApiError
          ? failure.status === 429
            ? "rate_limited"
            : failure.code
          : failure instanceof Error
            ? failure.message
            : "request_failed";
      setError(failureText(code));
    } finally {
      setBusy(false);
    }
  }

  return (
    <main className="flex min-h-dvh items-center justify-center px-4 py-10">
      <m.form
        onSubmit={submit}
        noValidate
        aria-labelledby="unlock-title"
        initial={{ opacity: 0, y: 6 }}
        animate={{ opacity: 1, y: 0 }}
        transition={{ duration: DURATION.slow, ease: EASE_OUT }}
        className="-mt-[8vh] w-full max-w-[380px] rounded-dialog border border-line bg-surface shadow-pop"
      >
        <header className="px-6 pt-6 pb-5">
          <h1 id="unlock-title" className="sr-only">
            {UNLOCK.title}
          </h1>
          <Wordmark size="lg" />
          <p className="mt-2 flex items-center gap-1.5 text-dense text-text-3">
            <ShieldCheck aria-hidden className="size-3.5" />
            {UNLOCK.caption}
          </p>
        </header>
        <div className="border-t border-line-subtle px-6 pt-5 pb-6">
          <label
            htmlFor="token"
            className="block text-dense font-medium text-text-2"
          >
            {UNLOCK.label}
          </label>
          <div
            className={cn(
              "mt-2 flex h-10 items-stretch overflow-hidden rounded-control border bg-raised transition-colors duration-[120ms] focus-within:border-accent-line",
              error ? "border-loss/60" : "border-line-strong",
            )}
          >
            <span className="flex items-center pl-3">
              <KeyRound aria-hidden className="size-4 text-text-3" />
            </span>
            <input
              id="token"
              name="token"
              type={shown ? "text" : "password"}
              autoComplete="current-password"
              autoCapitalize="off"
              spellCheck={false}
              autoFocus
              value={token}
              onChange={(e) => {
                setToken(e.target.value);
                if (error) setError("");
              }}
              placeholder={UNLOCK.placeholder}
              aria-invalid={!!error}
              aria-describedby="token-help"
              className="num min-w-0 flex-1 bg-transparent px-2.5 font-mono text-dense text-text outline-none placeholder:font-sans placeholder:text-text-4"
            />
            <button
              type="button"
              onClick={() => setShown((v) => !v)}
              aria-label={shown ? UNLOCK.hide : UNLOCK.show}
              aria-pressed={shown}
              className="flex w-9 cursor-pointer items-center justify-center text-text-3 transition-colors duration-[120ms] hover:text-text"
            >
              {shown ? (
                <EyeOff aria-hidden className="size-4" />
              ) : (
                <Eye aria-hidden className="size-4" />
              )}
            </button>
            <button
              type="submit"
              disabled={checking}
              className="flex cursor-pointer items-center gap-1.5 border-l border-line-strong bg-accent-soft px-3.5 text-dense font-medium text-text transition-colors duration-[120ms] hover:bg-accent-line/40 disabled:cursor-default disabled:opacity-70"
            >
              {checking ? (
                <Loader2 aria-hidden className="size-4 animate-spin" />
              ) : (
                <ArrowRight aria-hidden className="size-4" />
              )}
              {checking ? UNLOCK.submitting : UNLOCK.submit}
            </button>
          </div>
          <p
            id="token-help"
            role={error ? "alert" : undefined}
            className={cn(
              "mt-2 text-caption",
              error ? "text-loss" : "text-text-3",
            )}
          >
            {error || UNLOCK.helper}
          </p>
        </div>
      </m.form>
    </main>
  );
}
