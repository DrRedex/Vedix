"""Tier 2 solver adapters."""

from __future__ import annotations

from .base import AdapterOutcome, SolverAdapter
from .calculix import CalculiXAdapter
from .ngspice import NgspiceAdapter
from .openfoam import OpenFoamAdapter

__all__ = [
    "AdapterOutcome",
    "CalculiXAdapter",
    "NgspiceAdapter",
    "OpenFoamAdapter",
    "SolverAdapter",
]
