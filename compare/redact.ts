// the credential rules of both versions on made-up commands, and on real ones if history files are given:
//   bun compare/redact.ts [count] [seed] [history file...]
// Both may mirror the same shell history into the same index, so they have to agree on every command
import { join } from "node:path"

const [count = "100000", seed = "1", ...files] = process.argv.slice(2)
const checkout = process.env.TARDIGRADE_TS ?? join(process.env.HOME!, "projects/opencode-tardigrade")
const { redact } = await import(join(checkout, "src/redact.ts"))

let state = Number(seed) >>> 0
const next = () => ((state = (Math.imul(state, 1664525) + 1013904223) >>> 0), (state ^ (state >>> 15)) >>> 0)
const pick = <T>(xs: readonly T[]) => xs[next() % xs.length]!
const made = (n: number, chars: string) => Array.from({ length: n }, () => chars[next() % chars.length]).join("")
const B62 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
const HEX = "0123456789abcdef"

const secrets = [
  () => "Tr0ub4dor", () => "root", () => "hunter2-x", () => "483920", () => "$TOKEN", () => "$(cat /run/x)", () => "/run/secrets/x", () => "~/.ssh/id", () => "<token>", () => "true", () => "",
  () => made(8 + (next() % 40), B62), () => made(8 + (next() % 60), HEX), () => made(43, B62 + "+/") + "=", () => made(20, B62 + "_-"), () => "ghp_" + made(36, B62), () => "sk-" + made(30, B62 + "-"),
  () => `${made(9, "0123456789")}:${made(35, B62)}`, () => `eyJ${made(12, B62)}.${made(20, B62)}.${made(20, B62)}`, () => "AKIA" + made(16, B62.slice(0, 26)), () => "sha256-" + made(43, B62), () => "пароль", () => "a b", () => "it's", () => "😀x",
  () => `/nix/store/${made(32, "0123456789abcdfghijklmnpqrsvwxyz")}-hello-2.12`, () => `${made(20, HEX)}/${made(30, B62)}/x`, () => "[redacted]", () => "--force", () => "a=b", () => "'q u'", () => '"d\\"q"',
]
const words = (
  "curl wget xh sudo ssh sshpass docker podman login helm registry mysql mariadb-dump 7z zip redis-cli ldapsearch ssh-keygen openssl enc pass: smbclient nmcli iwctl aws npm adb pair fastboot unlock chpasswd passwd cryptsetup gpg base64 age agenix sops mkpasswd " +
  "gh auth wandb cachix authtoken vault echo printf print atuin register cargo bw ngrok config add-authtoken mullvad account set htpasswd rclone obscure oathtool xdotool type wtype git nix commit rev btih ntfy.sh/x WIFI:S:x;P: export env foo http postgres://me: https:// @host mongodb+srv://u: " +
  "password passphrase psk wifi-sec.psk secret_access_key _authToken TOKEN API_KEY apiKey api-key X-Auth-Token Authorization: Bearer Basic token secret key PASSWORD_FILE ask-password PWD cookie session_id max-tokens client_secret db.password me me: user: 'user\":\"me\" sha256: md5= digest build-1:"
).split(" ")
const glue = [" ", " ", " ", " ", "=", ":", ": ", " = ", '"', "'", "\\", "|", " | ", ";", "&&", "<<<", " <<< ", "\n", "\t", "/", ".", ",", "-", " -", " --", " -p ", " -p", " -P ", " -u ", " -U ", " -k ", " -S ", " -H '", "-w", "{", "}", "(", ")", "`", "$", "%", "@", "://", "\u00a0", "\\\n", "\r", '\\"', "é", "&"]
const command = () => {
  let s = ""
  for (let n = 2 + (next() % 9); n > 0; n--) s += (next() % 3 ? pick(words) : pick(secrets)()) + pick(glue)
  return s
}

const commands = Array.from({ length: Number(count) }, command)
for (const f of files) commands.push(...(await Bun.file(f).text()).split("\n"))
const input = [...new Set(commands.map((c) => c.replaceAll("\0", "").toWellFormed()))]
let t = performance.now()
const ours = input.map((c) => redact(c) as string)
const ts = performance.now() - t
t = performance.now()
const run = Bun.spawnSync([process.env.TARDIGRADE_RS ?? join(import.meta.dir, "../target/release/tardigrade"), "redact"], { stdin: Buffer.from(input.map((c) => c + "\0").join("")), stderr: "inherit" })
const theirs = run.stdout.toString().split("\0")
const rust = performance.now() - t
const diff = input.flatMap((c, i) => (ours[i] === theirs[i] ? [] : [i]))
const changed = input.filter((c, i) => c !== ours[i]).length
console.log(`${input.length} commands (${changed} with something taken out): ${diff.length} different. ts ${ts.toFixed(0)} ms, rust ${rust.toFixed(0)} ms`)
// made-up commands can be shown, real ones only by number
for (const i of diff.slice(0, Number(process.env.SHOW ?? 5))) console.log(i < Number(count) && !files.length ? JSON.stringify({ cmd: input[i], ts: ours[i], rust: theirs[i] }, null, 1) : `#${i}`)
process.exit(diff.length ? 1 : 0)
