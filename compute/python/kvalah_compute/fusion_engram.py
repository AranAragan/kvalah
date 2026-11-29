"""Local CPU reference for a causal, row-sparse Engram-inspired residual."""
import math

import torch
from torch import nn
from torch.nn import functional as F

from .errors import SidecarError


def bucket(tokens, order, buckets, seed):
    if order not in (2, 3) or type(buckets) is not int or not 2 <= buckets <= 2**30 or \
       type(seed) is not int or not 0 <= seed <= 0xFFFFFFFF or len(tokens) != order or \
       any(type(token) is not int or not 0 <= token <= 0xFFFFFFFF for token in tokens):
        raise SidecarError('INVALID_SCHEMA', 'invalid Engram hash input')
    value = 0x811C9DC5 ^ seed
    for token in tokens:
        for shift in range(0, 32, 8):
            value = ((value ^ ((token >> shift) & 255)) * 0x01000193) & 0xFFFFFFFF
    return value % buckets


def addresses(tokens, head, reset, prefix=()):
    """Padding is -1. An explicit reset marks the start of a new packed record."""
    history = list(prefix[-2:])
    order, buckets, seed = head
    indices = []
    for token, restart in zip(tokens, reset, strict=True):
        if restart or token == -1:
            history.clear()
        if token == -1:
            indices.append(-1)
            continue
        history.append(token)
        if len(history) >= order:
            indices.append(bucket(history[-order:], order, buckets, seed))
        else:
            indices.append(-1)
        del history[:-2]
    return indices, tuple(history)


class EngramReference(nn.Module):
    def __init__(self, width, dimension, heads, *, budget_bytes=64 * 1024**2, scale=0.25):
        super().__init__()
        if type(width) is not int or not 1 <= width <= 4096 or type(dimension) is not int or not 1 <= dimension <= 1024 or \
           not isinstance(heads, (tuple, list)) or not 1 <= len(heads) <= 8 or \
           type(budget_bytes) is not int or not 0 < budget_bytes <= 512 * 1024**2 or \
           type(scale) not in (int, float) or not 0 < scale <= 0.5:
            raise SidecarError('INVALID_SCHEMA', 'invalid Engram architecture')
        for head in heads:
            if not isinstance(head, (tuple, list)) or len(head) != 3 or type(head[0]) is not int or head[0] not in (2, 3):
                raise SidecarError('INVALID_SCHEMA', 'invalid Engram head')
            order, rows, seed = head
            bucket([0] * order, order, rows, seed)
        if len({tuple(head) for head in heads}) != len(heads):
            raise SidecarError('INVALID_SCHEMA', 'duplicate Engram head')
        channels = dimension * len(heads)
        self.parameter_count = dimension * sum(head[1] for head in heads) + 2 * channels * width + 1
        if self.parameter_count * 4 > budget_bytes:
            raise SidecarError('TOO_LARGE', 'Engram parameter budget would be exceeded')
        self.heads = tuple(tuple(head) for head in heads)
        self.scale = scale
        self.tables = nn.ModuleList(nn.Embedding(rows, dimension, sparse=True) for _, rows, _ in heads)
        self.keys = nn.Linear(channels, width, bias=False)
        self.values = nn.Linear(channels, width, bias=False)
        self.gate_bias = nn.Parameter(torch.zeros(()))
        nn.init.zeros_(self.values.weight)

    def forward(self, hidden, tokens, *, reset=None, prefixes=None):
        if tokens.ndim != 2 or not all(tokens.shape) or tokens.numel() > 262144 or hidden.ndim != 3 or \
           hidden.shape[:2] != tokens.shape or hidden.shape[2] != self.keys.out_features or hidden.dtype != self.keys.weight.dtype or \
           tokens.dtype not in (torch.int32, torch.int64) or hidden.device.type != 'cpu' or tokens.device.type != 'cpu' or \
           not torch.all((tokens >= -1) & (tokens <= 0xFFFFFFFF)).item():
            raise SidecarError('INVALID_SCHEMA', 'invalid Engram CPU input')
        if reset is not None and (reset.shape != tokens.shape or reset.dtype != torch.bool or reset.device.type != 'cpu'):
            raise SidecarError('INVALID_SCHEMA', 'invalid Engram reset mask')
        if prefixes is None:
            prefixes = [()] * tokens.shape[0]
        if len(prefixes) != tokens.shape[0] or any(len(p) > 2 or any(type(t) is not int or not 0 <= t <= 0xFFFFFFFF for t in p) for p in prefixes):
            raise SidecarError('INVALID_SCHEMA', 'invalid Engram streaming state')
        token_rows = tokens.tolist()
        resets = reset.tolist() if reset is not None else [[False] * tokens.shape[1]] * tokens.shape[0]
        vectors = []
        for head, table in zip(self.heads, self.tables, strict=True):
            indices, next_prefixes = zip(*(addresses(row, head, flag, prefix)
                                           for row, flag, prefix in zip(token_rows, resets, prefixes, strict=True)))
            flat = torch.tensor(indices, dtype=torch.int64).flatten()
            positions = flat.ge(0).nonzero().flatten()
            lookup = table(flat[positions])
            empty = hidden.new_zeros((tokens.numel(), table.embedding_dim))
            vectors.append(empty.index_copy(0, positions, lookup).reshape(*tokens.shape, table.embedding_dim))
        memory = torch.cat(vectors, dim=-1)
        q = F.normalize(hidden, dim=-1, eps=1e-6)
        k = F.normalize(self.keys(memory), dim=-1, eps=1e-6)
        gate = torch.sigmoid((q * k).sum(dim=-1, keepdim=True) * math.sqrt(hidden.shape[-1]) + self.gate_bias)
        return hidden + self.scale * gate * self.values(memory), next_prefixes


def merge_rows(parent, updates, policy):
    """Return only touched rows. Each tuple is (lease identity, tokens, sorted rows, absolute values)."""
    if policy not in ('masked', 'zero-delta') or parent.ndim != 2 or not parent.is_floating_point() or parent.device.type != 'cpu' or \
       not isinstance(updates, (list, tuple)) or not 0 < len(updates) <= 16 or any(
           not isinstance(u, (list, tuple)) or len(u) != 4 or not isinstance(u[0], str) for u in updates):
        raise SidecarError('INVALID_SCHEMA', 'invalid row merge configuration')
    weights = {}
    sums = {}
    seen = set()
    total = 0
    for identity, tokens, rows, values in sorted(updates, key=lambda item: item[0]):
        if not isinstance(identity, str) or not identity or identity in seen or type(tokens) is not int or not 0 < tokens <= 2**32 or \
           not isinstance(rows, (tuple, list)) or not rows or any(type(i) is not int or not 0 <= i < len(parent) for i in rows) or \
           list(rows) != sorted(set(rows)) or not isinstance(values, torch.Tensor) or values.shape != (len(rows), parent.shape[1]) or \
           values.dtype != parent.dtype or values.device.type != 'cpu':
            raise SidecarError('INVALID_SCHEMA', 'invalid row update')
        if not torch.isfinite(values).all().item():
            raise SidecarError('NONFINITE', 'non-finite row update')
        seen.add(identity)
        total += tokens
        for row, value in zip(rows, values, strict=True):
            prior = parent[row].double()
            if not torch.isfinite(prior).all().item():
                raise SidecarError('NONFINITE', 'non-finite parent row')
            contribution = value.double() * tokens
            sums[row] = sums[row] + contribution if row in sums else contribution
            weights[row] = weights.get(row, 0) + tokens
    if policy == 'masked':
        return {row: (sums[row] / weights[row]).to(parent.dtype) for row in sorted(weights)}
    return {row: ((sums[row] + parent[row].double() * (total - weights[row])) / total).to(parent.dtype) for row in sorted(weights)}
