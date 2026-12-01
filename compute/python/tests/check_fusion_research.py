import json
import math
import sys
import unittest

import torch
from safetensors.torch import load, save

from kvalah_compute.errors import SidecarError
from kvalah_compute.fusion_engram import EngramReference, bucket, merge_rows
from kvalah_compute.fusion_ffn_residual import BoundedFFNResidual
from kvalah_compute.fusion_mhc import LocalResidualMixer, sinkhorn


class ResearchReferences(unittest.TestCase):
    def setUp(self):
        torch.manual_seed(20261126)
        torch.set_num_threads(1)

    def test_engram_sparse_training_streaming_and_snapshot(self):
        block = EngramReference(8, 16, [(2, 257, 1), (3, 257, 2)])
        self.assertEqual(block.parameter_count, sum(p.numel() for p in block.parameters()))
        ids = torch.tensor([[1, 2, 3, 4, 5, 6, -1, 7, 8]])
        reset = torch.tensor([[False, False, False, True, False, False, False, False, False]])
        hidden = torch.randn(1, ids.shape[1], 8)
        target = hidden + torch.randn_like(hidden) * 0.1
        self.assertTrue(torch.equal(block(hidden, ids, reset=reset)[0], hidden))
        initial = [table.weight.detach().clone() for table in block.tables]
        opt = torch.optim.SGD(block.parameters(), lr=0.1)
        first_loss = None
        touched = [set(), set()]
        for _ in range(12):
            opt.zero_grad()
            generated, _ = block(hidden, ids, reset=reset)
            loss = (generated - target).square().mean()
            first_loss = loss.item() if first_loss is None else first_loss
            loss.backward()
            for table, seen in zip(block.tables, touched):
                self.assertTrue(table.weight.grad.is_sparse)
                sparse = table.weight.grad.coalesce()
                self.assertTrue(torch.isfinite(sparse.values()).all())
                seen.update(sparse.indices()[0].tolist())
            opt.step()
        self.assertLess(loss.item(), first_loss)
        for table, prior, seen in zip(block.tables, initial, touched):
            changed = (table.weight.detach() != prior).any(dim=1).nonzero().flatten().tolist()
            self.assertTrue(changed and set(changed) <= seen)
        whole, _ = block(hidden, ids, reset=reset)
        self.assertTrue(torch.equal(whole[:, [0, 3, 6, 7]], hidden[:, [0, 3, 6, 7]]))
        self.assertTrue(torch.allclose(whole[:, :4], block(hidden[:, :4], ids[:, :4], reset=reset[:, :4])[0]))
        stream, prefix = [], None
        for i in range(ids.shape[1]):
            output, prefix = block(hidden[:, i:i+1], ids[:, i:i+1], reset=reset[:, i:i+1], prefixes=prefix)
            stream.append(output)
        self.assertTrue(torch.allclose(whole, torch.cat(stream, dim=1), atol=1e-7))
        restored = EngramReference(8, 16, block.heads)
        restored.load_state_dict(load(save(block.state_dict())))
        self.assertTrue(torch.equal(restored(hidden, ids, reset=reset)[0], whole))
        for heads in [[None], [(100000000, 2, 1)], [(2, 100000000, 1)], [(2, 257, 1)] * 2]:
            with self.assertRaises(SidecarError):
                EngramReference(8, 16, heads)
        print(json.dumps({'reference': 'engram-cpu', 'params': block.parameter_count, 'steps': 12,
                          'touched_rows': [len(rows) for rows in touched], 'initial_loss': first_loss, 'final_loss': loss.item()}))

    def test_engram_row_merge_modes(self):
        parent = torch.tensor([[10.], [20.], [30.], [40.]])
        updates = [('b', 3, [0, 2], torch.tensor([[14.], [34.]])), ('a', 1, [0, 1], torch.tensor([[6.], [24.]]))]
        masked = merge_rows(parent, updates, 'masked')
        zero_delta = merge_rows(parent, updates[::-1], 'zero-delta')
        self.assertEqual({r: v.item() for r, v in masked.items()}, {0: 12, 1: 24, 2: 34})
        self.assertEqual({r: v.item() for r, v in zero_delta.items()}, {0: 12, 1: 21, 2: 33})
        self.assertEqual(parent.flatten().tolist(), [10, 20, 30, 40])
        malformed = [('c', 1, [2, 1], torch.zeros(2, 1)), ('c', 1, [4], torch.zeros(1, 1)),
                     ('c', 1, [1], torch.tensor([[float('nan')]])), updates[0]]
        for bad in malformed:
            with self.assertRaises(SidecarError):
                merge_rows(parent, updates + [bad], 'masked')

    def test_mhc_log_domain_constraints_and_gradient(self):
        for streams in (2, 4):
            logits = torch.randn(streams, streams, dtype=torch.float64)
            matrix, metrics = sinkhorn(logits, tolerance=1e-8)
            self.assertLessEqual(max(metrics['max_row_error'], metrics['max_col_error']), 1e-8)
            self.assertTrue((matrix >= 0).all())
            self.assertLessEqual(torch.linalg.matrix_norm(matrix, ord=2).item(), 1.000001)
            self.assertEqual(sinkhorn(logits.half())[0].dtype, torch.float32)
            self.assertTrue(torch.autograd.gradcheck(lambda x: sinkhorn(x, tolerance=1e-8)[0],
                                                     (logits.requires_grad_(),), atol=1e-5))
            mixer = LocalResidualMixer(streams)
            repeated = torch.randn(2, 3, 1, 5).repeat(1, 1, streams, 1)
            zero = torch.nn.Linear(5, 5, bias=False)
            zero.weight.data.zero_()
            mixed, _ = mixer(repeated, zero)
            self.assertTrue(torch.allclose(repeated, mixed, atol=1e-6))
            mixed.square().mean().backward()
            self.assertGreater(zero.weight.grad.norm().item(), 0)
            varied = torch.randn_like(repeated)
            mixed, metrics = mixer(varied, lambda values: values.square())
            mixed.square().mean().backward()
            self.assertTrue(torch.isfinite(mixer.logits.grad).all())
            self.assertGreater(mixer.logits.grad.norm().item(), 0)
            self.assertTrue(math.isfinite(mixer.post.grad.norm().item()))
            print(json.dumps({'reference': 'mhc-cpu', 'streams': streams, **metrics}))
        with self.assertRaises(SidecarError):
            sinkhorn(torch.tensor([[1000., 0.], [1000., -1000.]]), iterations=1)
        with self.assertRaises(SidecarError):
            sinkhorn(torch.full((2, 2), torch.inf))

    def test_ffn_identity_preserves_backbone_and_trains_down_projection(self):
        block = BoundedFFNResidual(8, 4)
        frozen = torch.nn.Linear(8, 8, bias=False).requires_grad_(False)
        inputs = frozen(torch.randn(6, 8))
        prior = frozen.weight.detach().clone()
        self.assertTrue(torch.equal(block(inputs), inputs))
        opt = torch.optim.SGD(block.parameters(), lr=0.1)
        gradients = []
        for _ in range(4):
            opt.zero_grad()
            (block(inputs) - 0.5 * inputs).square().mean().backward()
            gradients.append([p.grad.norm().item() for p in block.parameters()])
            opt.step()
        self.assertGreater(gradients[0][-1], 0)
        self.assertTrue(all(value > 0 and math.isfinite(value) for value in gradients[-1]))
        self.assertTrue(torch.equal(frozen.weight, prior))


if __name__ == '__main__':
    if '--hash-vectors' in sys.argv:
        vectors = json.load(sys.stdin)
        print(json.dumps([bucket(row['tokens'], row['order'], row['buckets'], row['seed']) for row in vectors]))
    else:
        unittest.main()
