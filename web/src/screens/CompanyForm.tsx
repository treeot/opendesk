import { useState, type FormEvent } from "react";
import Topbar from "../components/Topbar";
import type { CompanyLink } from "../lib/company";
import { formatId } from "../lib/settings";
import type { ConnectRequest } from "./ConnectForm";

export interface CompanyFormProps {
  link: CompanyLink;
  /** Why the last attempt or session ended. */
  message?: string;
  unsupported?: string | null;
  busy?: boolean;
  onConnect(request: ConnectRequest): void;
  /** Forget the link and show the ordinary form. */
  onLeave(): void;
}

/**
 * Shown when a link from a company's console opened the page. Anyone can make
 * such a link, so it says what the link chose and waits for the password.
 */
export default function CompanyForm({ link, message, unsupported, busy = false, onConnect, onLeave }: CompanyFormProps) {
  const [password, setPassword] = useState("");
  const [problem, setProblem] = useState<string | null>(null);
  const hosts = link.relays.map((relay) => new URL(relay.url).host);

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!password) return setProblem("Enter the device's password.");
    setProblem(null);
    onConnect({ target: link.target, password, authCode: "", relay: "", company: link });
  };

  const notice = unsupported ?? problem ?? message;

  return (
    <main className="app-shell web-shell">
      <Topbar viewerId={link.viewerId} />
      <section className="hero web-hero">
        <span className="eyebrow">OPENED FROM A LINK</span>
        <h1>Check the device, then connect.</h1>
        <p>A link chose the device and relay below. Enter the password only if you just opened this device from your company's console.</p>
      </section>
      <section className="card connect-card web-connect-card">
        {notice && <p className="message" role="alert">{notice}</p>}
        <dl className="web-link">
          <div>
            <dt>Device ID</dt>
            <dd className="web-link__id mono">{formatId(link.target)}</dd>
          </div>
          <div>
            <dt>Name given in the link</dt>
            <dd>{link.name ? <bdi>{link.name}</bdi> : "None"}</dd>
            <dd className="web-link__note">Not verified. Anyone can make a link with any name.</dd>
          </div>
          <div>
            <dt>{hosts.length > 1 ? "Relays, tried in this order" : "Relay"}</dt>
            <dd className="web-link__relays mono">{hosts.length > 1 ? <ol>{hosts.map((host, index) => <li key={index}>{host}</li>)}</ol> : hosts[0]}</dd>
          </div>
        </dl>
        <form onSubmit={submit} noValidate>
          <div className="connect-fields">
            <input className="remote-password-input" aria-label="Password" placeholder="The device's password" type="password" autoComplete="off" value={password} onChange={(event) => setPassword(event.target.value)} />
            <button className="primary-button" type="submit" disabled={busy || Boolean(unsupported)}>{busy ? "Connecting…" : "Connect"}</button>
          </div>
        </form>
        <p className="caption web-reassure">
          Links work for 5 minutes. After that, or if a dropped session can't reconnect, open the device from the console again.
        </p>
        <button className="quiet-button web-link__leave" type="button" onClick={onLeave}>Connect to another device</button>
      </section>
    </main>
  );
}
