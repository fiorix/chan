interface ProfileNoticeState {
  message: string | null;
}

/// The page's one notice: an error the person can dismiss.
export const profileNotice = $state<ProfileNoticeState>({
  message: null,
});

export function showProfileNotice(message: string): void {
  profileNotice.message = message;
}

export function dismissProfileNotice(): void {
  profileNotice.message = null;
}
