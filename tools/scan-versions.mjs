#!/usr/bin/env node
// Генератор встроенного индекса версий драйверов.
//
// Публичный каталог NVIDIA (AjaxDriverService.php) больше не обновляется:
// для актуальных видеокарт он возвращает пустой ответ. Но имя файла
// установщика на CDN устроено регулярно, поэтому существование любой версии
// можно проверить HEAD-запросом.
//
// Скрипт один раз обходит всё пространство версий и складывает результат в
// crates/kv-driver/data/versions.json. Дальше приложение использует этот
// файл как историю, а новые версии находит само тем же методом.
//
//   node tools/scan-versions.mjs [--from 450] [--to 640] [--concurrency 8]

import { writeFileSync, mkdirSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));
const OUT = resolve(HERE, "..", "crates", "kv-driver", "data", "versions.json");

const USER_AGENT = "Kvant/0.1.0 version-scan";

function arg(name, fallback) {
  const i = process.argv.indexOf(`--${name}`);
  return i >= 0 && process.argv[i + 1] ? Number(process.argv[i + 1]) : fallback;
}

const FROM_MAJOR = arg("from", 450);
const TO_MAJOR = arg("to", 640);
const CONCURRENCY = arg("concurrency", 8);
const TARGETS = ["desktop", "notebook"];

const urls = (version, target) => [
  `https://us.download.nvidia.com/Windows/${version}/${version}-${target}-win10-win11-64bit-international-dch-whql.exe`,
];

async function probe(version, target) {
  const url = urls(version, target)[0];
  try {
    const res = await fetch(url, { method: "HEAD", headers: { "User-Agent": USER_AGENT } });
    if (res.status !== 200) return null;
    const size = Number(res.headers.get("content-length")) || 0;
    return { version, target, size, url };
  } catch {
    return null;
  }
}

/** Проверяет версию на оба варианта: desktop и notebook. */
async function probeVersion(version) {
  const results = await Promise.all(TARGETS.map((t) => probe(version, t)));
  const found = results.filter(Boolean);
  if (found.length === 0) return null;
  return {
    version,
    size: Math.max(...found.map((r) => r.size)),
    desktop: found.some((r) => r.target === "desktop"),
    notebook: found.some((r) => r.target === "notebook"),
  };
}

async function main() {
  const majors = [];
  for (let m = FROM_MAJOR; m <= TO_MAJOR; m++) majors.push(m);

  const found = [];
  let done = 0;
  const total = majors.length * 100;
  let lastLog = 0;
  const startedAt = Date.now();

  let index = 0;
  const workers = Array.from({ length: CONCURRENCY }, async () => {
    for (;;) {
      const i = index++;
      if (i >= majors.length) return;

      const major = majors[i];
      const minors = [];
      for (let n = 0; n < 100; n++) minors.push(`${major}.${n}`);

      for (let j = 0; j < minors.length; j += CONCURRENCY) {
        const slice = minors.slice(j, j + CONCURRENCY);
        const results = await Promise.all(slice.map(probeVersion));
        for (const r of results) {
          done++;
          if (r) {
            found.push(r);
            console.log(`  ${r.version}  ${(r.size / 1048576).toFixed(0)} МБ`);
          }
        }
        const now = Date.now();
        if (now - lastLog > 10_000) {
          lastLog = now;
          const pct = ((done / total) * 100).toFixed(1);
          const rate = done / ((now - startedAt) / 1000);
          console.log(
            `progress: ${done}/${total} (${pct}%), найдено ${found.length}, ${rate.toFixed(1)} верс/с`
          );
        }
      }
    }
  });

  await Promise.all(workers);

  found.sort((a, b) => {
    const pa = a.version.split(".").map(Number);
    const pb = b.version.split(".").map(Number);
    return pa[0] - pb[0] || pa[1] - pb[1];
  });

  mkdirSync(dirname(OUT), { recursive: true });
  writeFileSync(
    OUT,
    JSON.stringify(
      {
        generated_by: "tools/scan-versions.mjs",
        user_agent: USER_AGENT,
        range: [FROM_MAJOR, TO_MAJOR],
        count: found.length,
        versions: found.map((v) => [v.version, v.size, v.desktop, v.notebook]),
      },
      null,
      1
    ) + "\n"
  );

  console.log(`готово: ${found.length} версий -> ${OUT}`);
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
