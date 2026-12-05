#!/usr/bin/env python3
"""Convert the reviewed NZBIndex inventory into coordinator queue requests."""

import argparse
import itertools
import json
import sqlite3
import sys
import uuid
from pathlib import Path


def clean(text, maximum):
    return "".join(char for char in (text or "") if char.isprintable()).strip()[:maximum]


def publication_rows(db, guids):
    where = f"AND p.guid IN ({','.join('?' for _ in guids)})" if guids else ""
    return db.execute(
        f"""
        SELECT p.guid, p.autor, p.nombre, p.calidad_anunciada, p.castellano_explicito,
               p.es, p.spa, p.lat, p.dual_multi, a.tipo, a.tmdb, a.temporada, a.episodio,
               a.titulo_pl3, a.titulo_publicado
        FROM publicaciones p JOIN asociaciones_revisadas a USING(guid)
        WHERE p.formato IN ('vídeo','paquete') AND a.tmdb IS NOT NULL {where}
        ORDER BY p.guid, a.tipo, a.tmdb, a.temporada, a.episodio, a.titulo_pl3 DESC
        """,
        guids,
    )


def item(guid, rows):
    unique = {}
    first = None
    for row in rows:
        first = first or row
        kind = {"película": "movie", "episodio": "series"}[row["tipo"]]
        key = (kind, row["tmdb"], row["temporada"], row["episodio"])
        if key in unique:
            continue
        languages = []
        if row["castellano_explicito"]:
            languages.append("castellano")
        elif row["es"] or row["spa"]:
            languages.append("español anunciado")
        if row["lat"]:
            languages.append("latino")
        if not languages and row["dual_multi"]:
            languages.append("DUAL/MULTI sin idioma confirmado")
        unique[key] = dict(
            kind=kind, tmdb_id=key[1], season=key[2], episode=key[3],
            quality=clean(row["calidad_anunciada"], 64) or "desconocida",
            audio=", ".join(languages) or "desconocido",
        )
    return dict(
        guid=guid,
        title=clean(first["titulo_pl3"] or first["titulo_publicado"] or first["nombre"], 512) or guid,
        source=clean(first["autor"], 256) or None,
        media=list(unique.values()),
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inventory", type=Path)
    selection = parser.add_mutually_exclusive_group(required=True)
    selection.add_argument("--guid", action="append", type=uuid.UUID)
    selection.add_argument("--all", action="store_true")
    parser.add_argument("--output-dir", type=Path, help="directory for paged queue requests")
    args = parser.parse_args()
    guids = list(dict.fromkeys(str(value) for value in (args.guid or [])))
    if (args.all or len(guids) > 200) and args.output_dir is None:
        parser.error("--output-dir is required for more than 200 publications")

    path = args.inventory.resolve().as_uri() + "?mode=ro"
    count = 0
    with sqlite3.connect(path, uri=True) as db:
        db.row_factory = sqlite3.Row
        rows = publication_rows(db, guids)
        items = (item(guid, group) for guid, group in itertools.groupby(rows, lambda r: r["guid"]))
        if guids:
            selected = list(items)
            missing = set(guids) - {entry["guid"] for entry in selected}
            if missing:
                parser.error(f"publications missing or unidentified: {', '.join(sorted(missing))}")
            items = iter(selected)
        if args.output_dir is None:
            print(json.dumps({"items": list(items)}, ensure_ascii=False))
            return
        args.output_dir.mkdir(parents=True, exist_ok=True)
        for number, batch in enumerate(iter(lambda: list(itertools.islice(items, 200)), []), 1):
            target = args.output_dir / f"external-nzbs-{number:05d}.json"
            with target.open("x", encoding="utf-8") as output:
                json.dump({"items": batch}, output, ensure_ascii=False)
            count += len(batch)
    print(f"{count} publications prepared", file=sys.stderr)


if __name__ == "__main__":
    main()
