import type { ReactNode } from "react";

import styles from "./Field.module.css";

export interface FieldProps {
  label: string;
  htmlFor?: string;
  hint?: string;
  error?: string;
  required?: boolean;
  children: ReactNode;
}

export function Field({ label, htmlFor, hint, error, required, children }: FieldProps) {
  const describedBy = error ? `${htmlFor}-error` : hint ? `${htmlFor}-hint` : undefined;
  return (
    <div className={styles.field}>
      <label className={styles.label} htmlFor={htmlFor}>
        {label}
        {required && <span className={styles.required}>*</span>}
      </label>
      <div className={styles.control} data-invalid={error ? "true" : undefined} aria-describedby={describedBy}>
        {children}
      </div>
      {hint && !error && (
        <p id={htmlFor ? `${htmlFor}-hint` : undefined} className={styles.hint}>
          {hint}
        </p>
      )}
      {error && (
        <p id={htmlFor ? `${htmlFor}-error` : undefined} className={styles.error} role="alert">
          {error}
        </p>
      )}
    </div>
  );
}
