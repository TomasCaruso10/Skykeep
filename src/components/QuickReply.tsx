/**
 * The Reply window (src-tauri/src/phone_reply.rs): a message the iPhone showed, answered from
 * here as a Mac answers one. Who it is from and what they said, a field, Send (or Enter). What is
 * typed goes from the iPhone itself, to that sender only; the window says plainly when it can't.
 * Escape leaves without sending.
 */
import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ArrowUp } from "lucide-react";
import { listenHere } from "../lib/listenHere";
import { useI18n, type Key } from "../lib/i18n";
import { phoneApi, type ReplyView } from "../lib/ipc";
import { composing } from "../lib/keys";
import "../styles/intake.css";

/** The words for each reason the backend gives (phone.rs `phone_reply_send`). */
const REASONS: Record<string, Key> = {
  notAllowed: "reply.notAllowed",
  unknownSender: "reply.unknownSender",
  notPaired: "reply.notPaired",
  off: "reply.off",
  gone: "reply.gone",
  timeout: "reply.timeout",
  maybeSent: "reply.maybeSent",
  unsupported: "reply.unsupported",
};

export function QuickReply({ initial }: { initial: string }) {
  const { t } = useI18n();
  const [key, setKey] = useState(initial);
  const [view, setView] = useState<ReplyView | null>(null);
  const [text, setText] = useState("");
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const field = useRef<HTMLTextAreaElement | null>(null);
  // While a reply is on its way, the window stays on its message: another Reply press waits
  // here and is shown once this one is done, and a second Enter never sends twice.
  const inFlight = useRef(false);
  const waiting = useRef<string | null>(null);
  const answer = (next: string) => {
    setView(null);
    setKey(next);
    setText("");
    setError(null);
    requestAnimationFrame(() => field.current?.focus());
  };

  useEffect(() => {
    let live = true;
    setError(null);
    phoneApi.replyInfo(key).then(
      (v) => {
        if (!live) return;
        setView(v);
        document.title = t("reply.to", { name: v.from });
      },
      () => live && setError(t("reply.gone")),
    );
    return () => {
      live = false;
    };
  }, [key, t]);

  // Asked again for another message while open: that one, with a fresh field.
  useEffect(() => {
    const stop = listenHere<string>("quince://phone-reply", (e) => {
      if (inFlight.current) waiting.current = e.payload;
      else answer(e.payload);
    });
    return () => {
      void stop.then((unlisten) => unlisten()).catch(() => {});
    };
  }, []);

  useEffect(() => {
    invoke("window_ready", { needsYou: true }).catch(() => {});
    field.current?.focus();
  }, []);

  const close = () => void phoneApi.replyClose().catch(() => window.close());

  async function send() {
    const body = text.trim();
    if (!body || inFlight.current || !view) return;
    inFlight.current = true;
    setSending(true);
    setError(null);
    try {
      await phoneApi.replySend(key, body);
      const next = waiting.current;
      waiting.current = null;
      if (next) answer(next);
      else close();
    } catch (e) {
      const why = String(e);
      setError(REASONS[why] ? t(REASONS[why]) : t("reply.failed", { why }));
      // The failed reply stays, with why, to fix or send again; a message asked for meanwhile
      // waits until this one has gone.
      requestAnimationFrame(() => field.current?.focus());
    } finally {
      inFlight.current = false;
      setSending(false);
    }
  }

  const initials = (view?.from ?? "")
    .split(/\s+/)
    .filter(Boolean)
    .slice(0, 2)
    .map((w) => w[0]?.toUpperCase())
    .join("");

  return (
    <main
      className="qr"
      onKeyDown={(e) => {
        if (composing(e)) return;
        if (e.key === "Escape") {
          e.preventDefault();
          close();
        }
      }}
    >
      <header className="qr-head" data-tauri-drag-region>
        {view?.face ? (
          <img className="qr-face" src={view.face} alt="" />
        ) : (
          <span className="qr-face is-initials" aria-hidden="true">{initials}</span>
        )}
        <span className="qr-name">{view?.from ?? ""}</span>
      </header>
      <p className="qr-said">{view?.said ?? ""}</p>
      <form
        className="qr-row"
        onSubmit={(e) => {
          e.preventDefault();
          void send();
        }}
      >
        <textarea
          ref={field}
          className="qr-field"
          rows={1}
          aria-label={t("reply.placeholder")}
          placeholder={t("reply.placeholder")}
          value={text}
          disabled={sending || !view}
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (composing(e)) return;
            if (e.key === "Enter" && !e.shiftKey) {
              e.preventDefault();
              void send();
            }
          }}
          autoFocus
          spellCheck
        />
        <button
          type="submit"
          className="qr-send"
          aria-label={t("reply.send")}
          disabled={!text.trim() || sending || !view}
        >
          <ArrowUp size={16} strokeWidth={2.5} />
        </button>
      </form>
      <p className={`qr-note${error ? " is-error" : ""}`} role="status">
        {sending ? t("reply.sending") : error ?? t("reply.hint")}
      </p>
    </main>
  );
}
