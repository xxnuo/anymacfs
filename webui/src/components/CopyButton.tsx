import React, { useState } from 'react';
import { copyToClipboard } from '../utils';
import { IconCheck, IconCopy } from './Icons';

interface CopyButtonProps {
  text: string;
  label?: string;
  copiedLabel?: string;
  className?: string;
}

export const CopyButton: React.FC<CopyButtonProps> = ({
  text,
  label = '复制',
  copiedLabel = '已复制',
  className = 'btn btn-secondary btn-xs',
}) => {
  const [copied, setCopied] = useState(false);

  const handleCopy = async () => {
    const ok = await copyToClipboard(text);
    if (ok) {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1600);
    }
  };

  return (
    <button type="button" className={className} onClick={handleCopy} title="复制到剪贴板">
      {copied ? <IconCheck size={13} /> : <IconCopy size={13} />}
      <span>{copied ? copiedLabel : label}</span>
    </button>
  );
};
