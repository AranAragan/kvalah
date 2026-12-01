'use strict';
const api = window.rustDiagnostics;
async function refresh() {
  const value = await api.state();
  const list = document.querySelector('#state');
  list.replaceChildren();
  for (const [name, label] of [
    ['Rust daemon', value.daemon_alive ? 'Запущен' : 'Недоступен'],
    ['Локальный канал', value.ipc_ready ? 'Готов' : 'Недоступен'],
    ['Python Sidecar', value.python_ready ? 'Проверен' : 'Готовность не подтверждена'],
    ['Допуск Compute', 'Оценивается отдельно'],
    ['Состояние', value.stale ? 'Последние сохранённые данные' : value.busy ? 'Идёт проверка' : value.reason ?? 'Ожидание']
  ]) {
    const dt = document.createElement('dt'), dd = document.createElement('dd');
    dt.textContent = name; dd.textContent = label; list.append(dt, dd);
  }
}
const result = document.querySelector('#result');
async function run(op) {
  const cancel = document.querySelector('#cancel');
  cancel.disabled = false;
  try { result.textContent = JSON.stringify(await api[op](),null,2); }
  catch (err) { result.textContent = String(err.message); }
  finally { cancel.disabled = true; await refresh(); }
}
document.querySelector('#refresh').onclick = refresh;
document.querySelector('#probe').onclick = () => run('probe');
document.querySelector('#tokenize').onclick = () => run('tokenize');
document.querySelector('#cancel').onclick = () => api.cancel();
refresh();

