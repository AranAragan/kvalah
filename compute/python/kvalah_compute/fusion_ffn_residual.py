"""Independent Fusion-04 CPU reference. Existing FFN checkpoints use their original layout."""
import torch
from torch import nn
from torch.nn import functional as F

from .errors import SidecarError


class BoundedFFNResidual(nn.Module):
    def __init__(self, width, inner, *, scale=0.125):
        super().__init__()
        if not all(type(n) is int and 0 < n <= 4096 for n in (width, inner)) or 3 * width * inner > 2**22 or \
           type(scale) not in (int, float) or not 0 < scale <= 0.5:
            raise SidecarError('INVALID_SCHEMA', 'invalid Fusion-04 reference dimensions or scale')
        self.gate = nn.Linear(width, inner, bias=False)
        self.up = nn.Linear(width, inner, bias=False)
        self.down = nn.Linear(inner, width, bias=False)
        self.scale = scale
        nn.init.zeros_(self.down.weight)

    def forward(self, hidden):
        normalized = F.rms_norm(hidden, (self.gate.in_features,), eps=1e-6)
        return hidden + self.scale * self.down(F.silu(self.gate(normalized)) * self.up(normalized))
