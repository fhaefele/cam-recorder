// The warnings of the session. Each keeps its row while others come.

export class WarningsPanel {
  constructor({list, none, omitted, badge}) {
    Object.assign(this, {list, none, omitted, badge, rows: new Map()});
  }

  update(warnings, omitted) {
    const ids = new Set(warnings.map(({id}) => id));
    for (const [id, row] of this.rows) {
      if (ids.has(id)) continue;
      row.remove();
      this.rows.delete(id);
    }
    for (const warning of warnings) {
      if (this.rows.has(warning.id)) continue;
      const row = createRow(warning);
      this.rows.set(warning.id, row);
      this.list.append(row);
    }
    const count = warnings.length + omitted;
    this.none.hidden = count > 0;
    this.badge.hidden = count === 0;
    this.badge.textContent = count;
    this.omitted.hidden = omitted === 0;
    this.omitted.textContent = `${omitted} earlier ${omitted === 1 ? 'warning is' : 'warnings are'} only in the session log.`;
  }
}

function createRow({summary, context, details}) {
  const row = document.createElement('li');
  const title = document.createElement('strong');
  title.textContent = summary;
  const about = document.createElement('span');
  about.className = 'note';
  about.textContent = context ?? '';
  const copy = document.createElement('button');
  copy.textContent = 'Copy JSON';
  copy.addEventListener('click', async () => {
    try {
      await navigator.clipboard.writeText(JSON.stringify(details, null, 2));
      copy.textContent = 'Copied';
    } catch {
      copy.textContent = 'Could not copy';
    }
  });
  row.append(title, about, copy);
  return row;
}
