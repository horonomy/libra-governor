import type { ReactNode } from "react";
import { guaranteeInfo } from "./guarantee";

export interface GuaranteeLabelProps {
  slug: string;
  /** The status document's own string, shown verbatim as passthrough. */
  reported?: string | null;
}

export function GuaranteeLabel({ slug, reported }: GuaranteeLabelProps): ReactNode {
  const info = guaranteeInfo(slug);
  return (
    <div className="lb-guarantee" data-hard-cap={info.hardCapWording || undefined}>
      <strong className="lb-guarantee-label">{info.label}</strong>
      <p className="lb-guarantee-detail">{info.detail}</p>
      {reported ? (
        <p className="lb-guarantee-reported">
          Reported as: <code data-passthrough>{reported}</code>
        </p>
      ) : null}
    </div>
  );
}
