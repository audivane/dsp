import type { ReactNode } from "react";

export function Row({ id, label, title, children }: { id: string; label: string; title: string; children: ReactNode }) {
  return (
    <div className="row">
      <label className="k" htmlFor={id} title={title}>
        {label}
      </label>
      {children}
    </div>
  );
}
