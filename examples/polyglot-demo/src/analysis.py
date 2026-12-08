#!/usr/bin/env python3
"""Summarise a CSV of sales."""
from dataclasses import dataclass
import csv


@dataclass
class Sale:
    region: str
    amount: float


def totals(path: str) -> dict[str, float]:
    out: dict[str, float] = {}
    with open(path, newline="") as f:
        for row in csv.DictReader(f):
            sale = Sale(row["region"], float(row["amount"]))
            out[sale.region] = out.get(sale.region, 0) + sale.amount
    return out


if __name__ == "__main__":
    for region, total in sorted(totals("sales.csv").items()):
        print(f"{region:<10} {total:>10,.2f}")
