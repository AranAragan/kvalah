"""Frozen comparison against the 04.3 NumPy equations. Run with the Rust
engine01_reference example as the only argument. No model or device needed.
"""
import json
import subprocess
import sys

import numpy as np


def compare(binary, inputs):
    parent = np.zeros((4, 896, 8), dtype="<f4")
    raw = subprocess.check_output([binary], input=parent.tobytes()+inputs.tobytes())
    states = np.frombuffer(raw, dtype="<f4").reshape(4, 3, *parent.shape)
    m, v = 0, 0
    errors = []
    for it, grad in enumerate(inputs, 1):
        g = grad / max(1., float(np.linalg.norm(grad)))
        m, v = .9*m+.1*g, .999*v+.001*g*g
        parent -= .004*(m/(1-.9**it))/(np.sqrt(v/(1-.999**it))+1e-8)
        oracle = np.stack((parent, m, v))
        np.testing.assert_allclose(states[it-1], oracle, atol=2e-7, rtol=2e-5, equal_nan=False)
        errors.append(np.max(np.abs(states[it-1]-oracle), axis=(1, 2, 3)).tolist())
    return errors


if __name__ == "__main__":
    rng = np.random.default_rng(39017)
    tests = []
    for norms in ((0, .2, .9999999, 1), (1.0000001, 12, 0, 1e7), (3, 4, 5, 6)):
        gradients = rng.standard_normal((4, 4, 896, 8)).astype("<f4")
        for t, norm in zip(gradients, norms):
            t *= norm / float(np.linalg.norm(t))
        tests.append(compare(sys.argv[1], gradients))
    print(json.dumps(dict(numpy=np.__version__, max_abs_b_m_v=tests)))
