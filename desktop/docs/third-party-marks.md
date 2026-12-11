# Third-party marks (Binance, Polymarket)

**Decision (2026-12-06): text-only identification. No exchange logo, icon or wordmark
artwork is bundled, embedded or rendered by Myrmeon.**

## Why

Exchange names are used only to identify which venue an account belongs to. They are not
used to suggest partnership, certification, sponsorship or endorsement. Before shipping an
official logo we checked the venues' public terms:

- Binance's public terms restrict use of the Binance name and logo: any use requires prior
  written consent for each specific instance and remains subject to Binance's branding
  guidelines ([Binance terms](https://www.binance.com/en/about-legal/terms-p2pro)). Binance
  community rules additionally prohibit logos that imply a cooperative relationship
  ([Binance chatroom guidelines](https://www.binance.com/en/about-legal/terms-chatroom-management)).
- Polymarket publishes a brand page and logo pack for references to Polymarket
  ([Polymarket brand assets](https://polymarket.com/zh-hant/brand)), but third-party
  catalogues note that downloading the files does not itself grant trademark, endorsement
  or commercial-use permission ([asvg note](https://asvg.app/icons/polymarket)).

Public distribution of this build therefore has no verified permission, so per the product
decision we ship **text only**. Nothing about the account, balance or refresh functionality
depends on the artwork.

## What this means in the app

- Account rows and the add-account chooser print `Binance` / `Polymarket` as text.
- No SVG, PNG or icon font of a third-party mark exists in `desktop/src`, `src-tauri` or the
  packaged bundle. The only image assets are Myrmeon's own ant mark and Tauri-generated app
  icons derived from it.
- Trademarks of Binance, Polymarket and any other venue remain the property of their owners
  and are **not** covered by Myrmeon's own open-source licence.

## If permission is obtained later

Record before adding anything:

1. the written permission or the exact brand-guideline clause that allows this use;
2. official asset URL, retrieval date and SHA-256 of the file actually shipped;
3. the guideline constraints (clear space, minimum size, colour variants, prohibited
   alterations) and where each is enforced in code;
4. a review that the placement cannot read as endorsement (no "official", no badge-like
   framing, no partner wording).

Until all four exist, keep text-only.
