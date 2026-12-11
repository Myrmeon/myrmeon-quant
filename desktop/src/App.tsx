import { CapturePage } from "./pages/Capture";
import { StrategyCenterPage } from "./pages/StrategyCenter";
import { SettingsPage } from "./pages/Settings";
import { t, type Language } from "./i18n";
import antMark from "./assets/brand/ant-64.png";
import wordmark from "./assets/brand/myrmeon-quant-wordmark.svg";
import wordmarkDark from "./assets/brand/myrmeon-quant-wordmark-dark.svg";
import { useEffect, useState } from "react";

type Page = "capture" | "strategies" | "settings";

const NAV: Page[] = ["capture", "strategies", "settings"];
const LANGUAGE_KEY = "myrmeon.v1.language";
const THEME_KEY = "myrmeon.v1.theme";

function applyTheme(value: string) {
  const resolved = value === "system"
    ? (window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark")
    : value;
  document.documentElement.dataset.theme = resolved === "light" ? "light" : "dark";
}

function readHash(): Page {
  const value = window.location.hash.replace(/^#\/?/, "");
  // The former #/research entry merges into the strategy center.
  if (value === "research") return "strategies";
  return (NAV as string[]).includes(value) ? (value as Page) : "capture";
}

function initialLanguage(): Language {
  try {
    return localStorage.getItem(LANGUAGE_KEY) === "en" ? "en" : "zh";
  } catch {
    return "zh";
  }
}

export default function App() {
  const [page, setPage] = useState<Page>(readHash);
  const [language, setLanguage] = useState<Language>(initialLanguage);
  const [theme, setTheme] = useState<string>(() => { try { return localStorage.getItem(THEME_KEY) ?? "dark"; } catch { return "dark"; } });

  useEffect(() => {
    const onHash = () => setPage(readHash());
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  useEffect(() => {
    applyTheme(theme);
  }, [theme]);

  useEffect(() => {
    try {
      localStorage.setItem(LANGUAGE_KEY, language);
    } catch {
      // Private browsing may refuse persistence; the in-memory language still applies.
    }
    document.documentElement.lang = language === "zh" ? "zh" : "en";
  }, [language]);

  const go = (next: Page) => {
    window.location.hash = `#/${next}`;
    setPage(next);
  };

  return (
    <div className="shell">
      <header className="topbar">
        <div className="brand">
          <img className="brand-ant" src={antMark} width={30} height={30} alt="" aria-hidden />
          <img className="brand-wordmark wordmark-for-dark" src={wordmarkDark} alt="Myrmeon Quant" />
          <img className="brand-wordmark wordmark-for-light" src={wordmark} alt="" aria-hidden />
        </div>
        <nav aria-label="Myrmeon Quant">
          {NAV.map((name) => (
            <button
              key={name}
              className={page === name ? "nav on" : "nav"}
              aria-current={page === name ? "page" : undefined}
              onClick={() => go(name)}
            >
              {t(language, name)}
            </button>
          ))}
        </nav>
        <div className="lang" role="radiogroup" aria-label={t(language, "language")}>
          <button role="radio" aria-checked={language === "zh"} className={language === "zh" ? "on" : ""} onClick={() => setLanguage("zh")}>
            中文
          </button>
          <button role="radio" aria-checked={language === "en"} className={language === "en" ? "on" : ""} onClick={() => setLanguage("en")}>
            English
          </button>
        </div>
      </header>
      <main>
        {page === "capture" ? <CapturePage language={language} /> : null}
        {page === "strategies" ? <StrategyCenterPage language={language} /> : null}
        {page === "settings" ? <SettingsPage language={language} onTheme={(value) => { setTheme(value); try { localStorage.setItem(THEME_KEY, value); } catch { /* display-only preference */ } }} /> : null}
      </main>
      <footer className="muted small">{t(language, "generatedBy")}</footer>
    </div>
  );
}
