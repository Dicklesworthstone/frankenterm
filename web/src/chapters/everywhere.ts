import { escape } from "../layout";
import { chapterClose, chapterOpen, picture, section, type Chapter, type Ctx } from "../parts";

export const everywhere: Chapter = {
  id: "everywhere",
  number: "07",
  label: "iPhone and iPad",
  short: "Devices",
  icon: "devices",
  colour: "#2dd4bf",
  title: "Your fleet, *in your pocket*.",
  thesis:
    "The FrankenTerm app for iPhone and iPad opens SSH terminals on your machines and attaches to the panes already running there. Your Mac passes it the machines and keys through the camera, offline and without an account.",
  stats: [
    ["5/s", "encrypted QR symbols"],
    ["0", "servers in between"],
    ["Face ID", "guards your SSH keys"],
  ],
  sections: [
    ["phone", "The iPhone app"],
    ["qr", "Camera transfer"],
  ],
};

/** iPhone screenshots from the app's own UI journey (OfflineRestoreConnectUITests) on an iPhone 17 Pro simulator. */
const PHONES: [name: string, title: string, text: string, alt: string][] = [
  [
    "ios-terminal",
    "Answer the prompt",
    "A real terminal with a key row for ctrl, alt, esc, tab and the arrows. Approve Claude Code’s edit from wherever you are.",
    "The FrankenTerm iPhone app on the machine studio: Claude Code asks whether to make an edit to main.rs, with the options Yes, Yes and don’t ask again, and No. Below is a shell prompt and the keyboard with a row of ctrl, alt, esc, tab and arrow keys.",
  ],
  [
    "ios-machine",
    "Every machine in its colors",
    "Each machine keeps the theme it has on your Mac, so you always know which one you are typing into.",
    "The machine page for studio in the iPhone app: its FrankenTerm Azure theme with a strip of its colors, a Connect button, routes, remote files and a Connect with Group switch.",
  ],
  [
    "ios-select",
    "Copy what it printed",
    "Freeze the output, select exactly the lines you need, and copy or share them. Soft wraps are joined for you.",
    "The Select Output sheet in the iPhone app, showing a frozen copy of the Claude Code prompt and a shell command, with Select All, Copy Selection and Share Selection buttons.",
  ],
];

/**
 * The transfer, in order: three states of the Mac exporter (a scratch build pressed its own buttons on a timer,
 * since nothing here may click), then the phone once the package is open.
 */
const STEPS: [shot: string, ratio: number, phone: boolean, title: string, text: string, alt: string][] = [
  [
    "exp-review",
    1100 / 620,
    false,
    "Send to iPhone",
    "The Mac exporter loads the machines you use in FrankenTerm and the SSH keys their routes need.",
    "The FrankenTerm Export window on a Mac: three machines, studio, build-01 and gpu-box, each in its own color, with one key, and a Send to iPhone button.",
  ],
  [
    "exp-qr",
    1882 / 1892,
    false,
    "Scan the stream",
    "The phone reads an animated stream of encrypted QR codes. It is fountain-coded, so the phone can start at any frame and finish even when it misses a few.",
    "The FrankenTerm Export window, titled Send to your iPhone, playing an encrypted QR code at five symbols a second, with Pause, Show Transfer Code and speed controls.",
  ],
  [
    "exp-code",
    1882 / 1892,
    false,
    "Unlock it",
    "A separate transfer code, shown only when you ask, opens the package. Without it the stream is ciphertext.",
    "The FrankenTerm Export window showing the private transfer code as a QR code and as text, with playback paused and covered.",
  ],
  [
    "ios-restored",
    600 / 1305,
    true,
    "Connect",
    "Machines, themes, routes and keys arrive together, ready to connect whenever you like.",
    "The iPhone app after the transfer: a green check, 3 machines added, restored offline, with studio, build-01 and gpu-box listed in their colors.",
  ],
];

const phone = (ctx: Ctx, name: string, alt: string, eager = false) =>
  `<div class="iphone">${picture(ctx, { name, widths: [600], ratio: 600 / 1305, sizes: "(min-width: 900px) 18rem, 70vw", alt, eager })}</div>`;

export const renderEverywhere = (ctx: Ctx) =>
  chapterOpen(everywhere) +
  section({
    id: "phone",
    eyebrow: "iPhone and iPad",
    title: "The same panes, *away from your desk*.",
    kicker:
      "A SwiftUI app with its own native terminal engine. It signs in over SSH with keys kept in the Keychain behind Face ID, reconnects on its own when the network drops, and lists every machine and terminal in one place.",
    more: ["Four-surface matrix", "four-surface-platform--companion-cli-matrix"],
    // Focusable, because on a phone the row scrolls sideways and a keyboard must be able to scroll it too.
    body: `<ul class="phones" tabindex="0" aria-label="iPhone app screenshots">${PHONES.map(
      ([name, t, text, alt]) => `<li class="reveal">${phone(ctx, name, alt)}<h4>${escape(t)}</h4><p>${escape(text)}</p></li>`,
    ).join("")}</ul>`,
    ref: ctx.ref,
  }) +
  section({
    id: "qr",
    eyebrow: "Camera transfer",
    title: "From Mac to iPhone, *through the camera*.",
    kicker:
      "The exporter seals your machines, routes and chosen keys with ChaCha20-Poly1305 and plays them as QR codes, five a second. The phone checks every piece before using it and drops any corrupted symbol.",
    body: `<ol class="transfer">${STEPS.map(
      ([shot, ratio, isPhone, t, text, alt], i) =>
        `<li class="reveal"><div class="tr-media${isPhone ? " is-phone" : ""}">${
          isPhone
            ? phone(ctx, shot, alt)
            : picture(ctx, { name: shot, widths: [1100], ratio, sizes: "(min-width: 1100px) 22rem, (min-width: 640px) 45vw, 92vw", alt })
        }</div><p class="tr-step"><span class="num">${i + 1}</span>${escape(t)}</p><p>${escape(text)}</p></li>`,
    ).join("")}</ol>`,
    ref: ctx.ref,
  }) +
  chapterClose;
