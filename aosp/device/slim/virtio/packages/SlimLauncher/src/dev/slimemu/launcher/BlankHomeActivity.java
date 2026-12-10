package dev.slimemu.launcher;

import android.app.Activity;
import android.graphics.Color;
import android.os.Bundle;
import android.view.View;

/**
 * Ultra-lightweight blank Home Activity for Slim Android Emulator.
 * Avoids Launcher3 widgets, icons, wallpapers, and animations so cold boot
 * settles immediately with minimal RAM usage.
 */
public final class BlankHomeActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        View root = new View(this);
        root.setBackgroundColor(Color.BLACK);
        root.setContentDescription("slim_home");
        setContentView(root);
    }
}
