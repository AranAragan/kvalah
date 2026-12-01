"""Local stream mixing reference with a checked doubly stochastic residual map."""
import torch
from torch import nn

from .errors import SidecarError


def sinkhorn(logits, *, iterations=256, tolerance=1e-5):
    if logits.ndim < 2 or logits.shape[-1] not in (2, 4) or logits.shape[-1] != logits.shape[-2] or \
       logits.numel() == 0 or not logits.is_floating_point() or type(iterations) is not int or not 1 <= iterations <= 512 or \
       type(tolerance) not in (int, float) or not 1e-8 <= tolerance <= 1e-3:
        raise SidecarError('INVALID_SCHEMA', 'invalid local mHC projection configuration')
    if not torch.isfinite(logits).all().item():
        raise SidecarError('NONFINITE', 'mHC logits must be finite')
    work = logits if logits.dtype == torch.float64 else logits.float()
    for count in range(1, iterations + 1):
        work = work - work.logsumexp(dim=-1, keepdim=True)
        work = work - work.logsumexp(dim=-2, keepdim=True)
        projected = work.exp()
        row_error = (projected.sum(dim=-1) - 1).abs().max().item()
        col_error = (projected.sum(dim=-2) - 1).abs().max().item()
        if max(row_error, col_error) <= tolerance:
            return projected, {'iterations': count, 'max_row_error': row_error, 'max_col_error': col_error}
    raise SidecarError('INVALID_SCHEMA', 'mHC projection did not converge within its budget')


class LocalResidualMixer(nn.Module):
    def __init__(self, streams, *, scale=0.25):
        super().__init__()
        if type(streams) is not int or streams not in (2, 4) or type(scale) not in (int, float) or not 0 < scale <= 0.5:
            raise SidecarError('INVALID_SCHEMA', 'invalid local mHC residual mixer')
        self.logits = nn.Parameter(torch.eye(streams) * 4)
        self.pre = nn.Parameter(torch.zeros(streams))
        self.post = nn.Parameter(torch.zeros(streams))
        self.scale = scale

    def forward(self, states, residual):
        if states.ndim < 2 or states.shape[-2] != len(self.pre) or not states.is_floating_point():
            raise SidecarError('INVALID_SCHEMA', 'invalid local mHC stream layout')
        matrix, diagnostics = sinkhorn(self.logits)
        inputs = torch.einsum('s,...sd->...d', self.pre.softmax(dim=0).to(states.dtype), states)
        delta = residual(inputs)
        if delta.shape != inputs.shape or not torch.isfinite(delta).all().item():
            raise SidecarError('INVALID_SCHEMA', 'invalid local mHC residual')
        mixed = torch.einsum('ij,...jd->...id', matrix, states.to(matrix.dtype)).to(states.dtype)
        post = (2 * self.post.sigmoid()).to(states.dtype)
        return mixed + self.scale * torch.einsum('s,...d->...sd', post, delta), diagnostics
