import StorageOfflineNotice, { useMediaStorageError } from './StorageOfflineNotice';

export default function ImagePreview({ src, alt }) {
  const storage = useMediaStorageError(src);
  return (
    <div
      className="preview-image-wrap"
      style={{
        display: 'flex',
        alignItems: 'center',
        justifyContent: 'center',
        width: '100%',
        height: '100%',
        background: 'var(--paper-2)',
        overflow: 'hidden',
      }}
    >
      {storage.error ? (
        <StorageOfflineNotice error={storage.error} onRetry={storage.retry} />
      ) : (
        <a href={src} target="_blank" rel="noreferrer noopener" style={{ display: 'contents' }}>
          <img
            key={storage.attempt}
            src={src}
            alt={alt || ''}
            onError={storage.check}
            style={{
              objectFit: 'contain',
              maxHeight: '100%',
              maxWidth: '100%',
              display: 'block',
              cursor: 'pointer',
            }}
          />
        </a>
      )}
    </div>
  );
}
